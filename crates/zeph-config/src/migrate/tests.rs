// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Unit tests for config migration steps and the [`ConfigMigrator`](super::ConfigMigrator).

use super::*;
use std::assert_matches;

#[test]
fn migrations_registry_has_all_steps() {
    assert_eq!(
        MIGRATIONS.len(),
        130,
        "MIGRATIONS registry must contain all 130 sequential steps"
    );
    for m in MIGRATIONS.iter() {
        assert!(
            !m.name().is_empty(),
            "each migration must have a non-empty name"
        );
    }
}

#[test]
fn migrations_registry_applies_to_empty_config() {
    let mut toml = String::new();
    for m in MIGRATIONS.iter() {
        toml = m
            .apply(&toml)
            .expect("migration must not fail on empty config")
            .output;
    }
    // After all steps, the output should at minimum be valid TOML (parseable).
    toml.parse::<toml_edit::DocumentMut>()
        .expect("registry output must be valid TOML");
}

#[test]
fn empty_config_gets_sections_as_comments() {
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate("").expect("migrate empty");
    // Should have added sections since reference is non-empty.
    assert!(result.changed_count > 0 || !result.sections_changed.is_empty());
    // Output should mention at least agent section.
    assert!(
        result.output.contains("[agent]") || result.output.contains("# [agent]"),
        "expected agent section in output, got:\n{}",
        result.output
    );
}

#[test]
fn existing_values_not_overwritten() {
    let user = r#"
[agent]
name = "MyAgent"
max_tool_iterations = 5
"#;
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    // Original name preserved.
    assert!(
        result.output.contains("name = \"MyAgent\""),
        "user value should be preserved"
    );
    assert!(
        result.output.contains("max_tool_iterations = 5"),
        "user value should be preserved"
    );
    // Should not appear as commented default.
    assert!(
        !result.output.contains("# max_tool_iterations = 10"),
        "already-set key should not appear as comment"
    );
}

#[test]
fn missing_nested_key_added_as_comment() {
    // User has [memory] but is missing some keys.
    let user = r#"
[memory]
sqlite_path = ".zeph/data/zeph.db"
"#;
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    // history_limit should be added as comment since it's in reference.
    assert!(
        result.output.contains("# history_limit"),
        "missing key should be added as comment, got:\n{}",
        result.output
    );
}

#[test]
fn unknown_user_keys_preserved() {
    let user = r#"
[agent]
name = "Test"
my_custom_key = "preserved"
"#;
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    assert!(
        result.output.contains("my_custom_key = \"preserved\""),
        "custom user keys must not be removed"
    );
}

#[test]
fn idempotent() {
    let migrator = ConfigMigrator::new();
    let first = migrator
        .migrate("[agent]\nname = \"Zeph\"\n")
        .expect("first migrate");
    let second = migrator.migrate(&first.output).expect("second migrate");
    assert_eq!(
        first.output, second.output,
        "idempotent: full output must be identical on second run"
    );
}

#[test]
fn malformed_input_returns_error() {
    let migrator = ConfigMigrator::new();
    let err = migrator
        .migrate("[[invalid toml [[[")
        .expect_err("should error");
    assert_matches!(err, MigrateError::Parse(_), "expected Parse error");
}

#[test]
fn array_of_tables_preserved() {
    let user = r#"
[mcp]
allowed_commands = ["npx"]

[[mcp.servers]]
id = "my-server"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
"#;
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    // User's [[mcp.servers]] entry must survive.
    assert!(
        result.output.contains("[[mcp.servers]]"),
        "array-of-tables entries must be preserved"
    );
    assert!(result.output.contains("id = \"my-server\""));
}

#[test]
fn canonical_ordering_applied() {
    // Put memory before agent intentionally.
    let user = r#"
[memory]
sqlite_path = ".zeph/data/zeph.db"

[agent]
name = "Test"
"#;
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    // agent should appear before memory in canonical order.
    let agent_pos = result.output.find("[agent]");
    let memory_pos = result.output.find("[memory]");
    if let (Some(a), Some(m)) = (agent_pos, memory_pos) {
        assert!(a < m, "agent section should precede memory section");
    }
}

#[test]
fn value_to_toml_string_formats_correctly() {
    use toml_edit::Formatted;

    let s = make_formatted_str("hello");
    assert_eq!(value_to_toml_string(&s), "\"hello\"");

    let i = Value::Integer(Formatted::new(42_i64));
    assert_eq!(value_to_toml_string(&i), "42");

    let b = Value::Boolean(Formatted::new(true));
    assert_eq!(value_to_toml_string(&b), "true");

    let f = Value::Float(Formatted::new(1.0_f64));
    assert_eq!(value_to_toml_string(&f), "1.0");

    let f2 = Value::Float(Formatted::new(157_f64 / 50.0));
    assert_eq!(value_to_toml_string(&f2), "3.14");

    let arr: Array = ["a", "b"].iter().map(|s| make_formatted_str(s)).collect();
    let arr_val = Value::Array(arr);
    assert_eq!(value_to_toml_string(&arr_val), r#"["a", "b"]"#);

    let empty_arr = Value::Array(Array::new());
    assert_eq!(value_to_toml_string(&empty_arr), "[]");
}

#[test]
fn idempotent_full_output_unchanged() {
    // Stronger idempotency: the entire output string must not change on a second pass.
    let migrator = ConfigMigrator::new();
    let first = migrator
        .migrate("[agent]\nname = \"Zeph\"\n")
        .expect("first migrate");
    let second = migrator.migrate(&first.output).expect("second migrate");
    assert_eq!(
        first.output, second.output,
        "full output string must be identical after second migration pass"
    );
}

#[test]
fn full_config_produces_zero_additions() {
    // Migrating the reference config itself should add nothing new.
    let reference = include_str!("../../config/default.toml");
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(reference).expect("migrate reference");
    assert_eq!(
        result.changed_count, 0,
        "migrating the canonical reference should add nothing (changed_count = {})",
        result.changed_count
    );
    assert!(
        result.sections_changed.is_empty(),
        "migrating the canonical reference should report no sections_changed: {:?}",
        result.sections_changed
    );
}

#[test]
fn empty_config_changed_count_is_positive() {
    // Stricter variant of empty_config_gets_sections_as_comments.
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate("").expect("migrate empty");
    assert!(
        result.changed_count > 0,
        "empty config must report changed_count > 0"
    );
}

// IMPL-04: verify that [security.guardrail] is injected as commented defaults
// for a pre-guardrail config that has [security] but no [security.guardrail].
#[test]
fn security_without_guardrail_gets_guardrail_commented() {
    let user = "[security]\nredact_secrets = true\n";
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    // The generic diff mechanism must add guardrail keys as commented defaults.
    assert!(
        result.output.contains("guardrail"),
        "migration must add guardrail keys for configs without [security.guardrail]: \
             got:\n{}",
        result.output
    );
}

#[test]
fn quarantine_without_fail_strategy_gets_fail_strategy_commented() {
    // #6495: QuarantineConfig gained a `fail_strategy` field. The generic diff mechanism
    // (same as the guardrail test above) must add it as a commented default for existing
    // configs that only set the older quarantine keys.
    let user =
        "[security.content_isolation.quarantine]\nenabled = true\nsources = [\"web_scrape\"]\n";
    let migrator = ConfigMigrator::new();
    let result = migrator.migrate(user).expect("migrate");
    assert!(
        result.output.contains("fail_strategy"),
        "migration must add fail_strategy for quarantine configs missing it: got:\n{}",
        result.output
    );
    // Existing user values must survive the migration untouched.
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("web_scrape"));
}

#[test]
fn migrate_reference_contains_tools_policy() {
    // IMP-NO-MIGRATE-CONFIG: verify that the embedded default.toml (the canonical reference
    // used by ConfigMigrator) contains a [tools.policy] section. This ensures that
    // `zeph --migrate-config` will surface the section to users as a discoverable commented
    // block, even if it cannot be injected as a live sub-table via toml_edit's round-trip.
    let reference = include_str!("../../config/default.toml");
    assert!(
        reference.contains("[tools.policy]"),
        "default.toml must contain [tools.policy] section so migrate-config can surface it"
    );
    assert!(
        reference.contains("enabled = false"),
        "tools.policy section must include enabled = false default"
    );
}

#[test]
fn migrate_reference_contains_probe_section() {
    // default.toml must contain the probe section comment block so users can discover it
    // when reading the file directly or after running --migrate-config.
    let reference = include_str!("../../config/default.toml");
    assert!(
        reference.contains("[memory.compression.probe]"),
        "default.toml must contain [memory.compression.probe] section comment"
    );
    assert!(
        reference.contains("hard_fail_threshold"),
        "probe section must include hard_fail_threshold default"
    );
}

// ─── migrate_llm_to_providers ─────────────────────────────────────────────

#[test]
fn migrate_llm_no_llm_section_is_noop() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_llm_already_new_format_is_noop() {
    let src = r#"
[llm]
[[llm.providers]]
type = "ollama"
model = "qwen3:8b"
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
}

#[test]
fn migrate_llm_ollama_produces_providers_block() {
    let src = r#"
[llm]
provider = "ollama"
model = "qwen3:8b"
base_url = "http://localhost:11434"
embedding_model = "nomic-embed-text"
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        result.output.contains("[[llm.providers]]"),
        "should contain [[llm.providers]]:\n{}",
        result.output
    );
    assert!(
        result.output.contains("type = \"ollama\""),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("model = \"qwen3:8b\""),
        "{}",
        result.output
    );
}

#[test]
fn migrate_llm_claude_produces_providers_block() {
    let src = r#"
[llm]
provider = "claude"

[llm.cloud]
model = "claude-sonnet-5"
max_tokens = 8192
server_compaction = true
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        result.output.contains("[[llm.providers]]"),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("type = \"claude\""),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("model = \"claude-sonnet-5\""),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("server_compaction = true"),
        "{}",
        result.output
    );
}

#[test]
fn migrate_llm_openai_copies_fields() {
    let src = r#"
[llm]
provider = "openai"

[llm.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-4o"
max_tokens = 4096
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        result.output.contains("type = \"openai\""),
        "{}",
        result.output
    );
    assert!(
        result
            .output
            .contains("base_url = \"https://api.openai.com/v1\""),
        "{}",
        result.output
    );
}

#[test]
fn migrate_llm_gemini_copies_fields() {
    let src = r#"
[llm]
provider = "gemini"

[llm.gemini]
model = "gemini-2.0-flash"
max_tokens = 8192
base_url = "https://generativelanguage.googleapis.com"
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        result.output.contains("type = \"gemini\""),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("model = \"gemini-2.0-flash\""),
        "{}",
        result.output
    );
}

#[test]
fn migrate_llm_compatible_copies_multiple_entries() {
    let src = r#"
[llm]
provider = "compatible"

[[llm.compatible]]
name = "proxy-a"
base_url = "http://proxy-a:8080/v1"
model = "llama3"
max_tokens = 4096

[[llm.compatible]]
name = "proxy-b"
base_url = "http://proxy-b:8080/v1"
model = "mistral"
max_tokens = 2048
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    // Both compatible entries should be emitted.
    let count = result.output.matches("[[llm.providers]]").count();
    assert_eq!(
        count, 2,
        "expected 2 [[llm.providers]] blocks:\n{}",
        result.output
    );
    assert!(
        result.output.contains("name = \"proxy-a\""),
        "{}",
        result.output
    );
    assert!(
        result.output.contains("name = \"proxy-b\""),
        "{}",
        result.output
    );
}

#[test]
fn migrate_llm_mixed_format_errors() {
    // Legacy + new format together should produce an error.
    let src = r#"
[llm]
provider = "ollama"

[[llm.providers]]
type = "ollama"
"#;
    assert!(
        migrate_llm_to_providers(src).is_err(),
        "mixed format must return error"
    );
}

// ─── migrate_stt_to_provider ──────────────────────────────────────────────

#[test]
fn stt_migration_no_stt_section_returns_unchanged() {
    let src =
        "[llm]\n\n[[llm.providers]]\ntype = \"openai\"\nname = \"quality\"\nmodel = \"gpt-5.4\"\n";
    let result = migrate_stt_to_provider(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn stt_migration_no_model_or_base_url_returns_unchanged() {
    let src = "[llm]\n\n[[llm.providers]]\ntype = \"openai\"\nname = \"quality\"\n\n[llm.stt]\nprovider = \"quality\"\nlanguage = \"en\"\n";
    let result = migrate_stt_to_provider(src).unwrap();
    assert_eq!(result.changed_count, 0);
}

#[test]
fn stt_migration_moves_model_to_provider_entry() {
    let src = r#"
[llm]

[[llm.providers]]
type = "openai"
name = "quality"
model = "gpt-5.4"

[llm.stt]
provider = "quality"
model = "gpt-4o-mini-transcribe"
language = "en"
"#;
    let result = migrate_stt_to_provider(src).unwrap();
    assert_eq!(result.changed_count, 1);
    // stt_model should appear in providers entry.
    assert!(
        result.output.contains("stt_model"),
        "stt_model must be in output"
    );
    // model should be removed from [llm.stt].
    // The output should parse cleanly.
    let doc: toml_edit::DocumentMut = result.output.parse().unwrap();
    let stt = doc
        .get("llm")
        .and_then(toml_edit::Item::as_table)
        .and_then(|l| l.get("stt"))
        .and_then(toml_edit::Item::as_table)
        .unwrap();
    assert!(
        stt.get("model").is_none(),
        "model must be removed from [llm.stt]"
    );
    assert_eq!(
        stt.get("provider").and_then(toml_edit::Item::as_str),
        Some("quality")
    );
}

#[test]
fn stt_migration_creates_new_provider_when_no_match() {
    let src = r#"
[llm]

[[llm.providers]]
type = "ollama"
name = "local"
model = "qwen3:8b"

[llm.stt]
provider = "whisper"
model = "whisper-1"
base_url = "https://api.openai.com/v1"
language = "en"
"#;
    let result = migrate_stt_to_provider(src).unwrap();
    assert!(
        result.output.contains("openai-stt"),
        "new entry name must be openai-stt"
    );
    assert!(
        result.output.contains("stt_model"),
        "stt_model must be in output"
    );
}

#[test]
fn stt_migration_candle_whisper_creates_candle_entry() {
    let src = r#"
[llm]

[llm.stt]
provider = "candle-whisper"
model = "openai/whisper-tiny"
language = "auto"
"#;
    let result = migrate_stt_to_provider(src).unwrap();
    assert!(
        result.output.contains("local-whisper"),
        "candle entry name must be local-whisper"
    );
    assert!(result.output.contains("candle"), "type must be candle");
}

#[test]
fn stt_migration_w2_assigns_explicit_name() {
    // Provider has no explicit name (type = "openai") — migration must assign one.
    let src = r#"
[llm]

[[llm.providers]]
type = "openai"
model = "gpt-5.4"

[llm.stt]
provider = "openai"
model = "whisper-1"
language = "auto"
"#;
    let result = migrate_stt_to_provider(src).unwrap();
    let doc: toml_edit::DocumentMut = result.output.parse().unwrap();
    let providers = doc
        .get("llm")
        .and_then(toml_edit::Item::as_table)
        .and_then(|l| l.get("providers"))
        .and_then(toml_edit::Item::as_array_of_tables)
        .unwrap();
    let entry = providers
        .iter()
        .find(|t| t.get("stt_model").is_some())
        .unwrap();
    // Must have an explicit `name` field (W2).
    assert!(
        entry.get("name").is_some(),
        "migrated entry must have explicit name"
    );
}

#[test]
fn stt_migration_removes_base_url_from_stt_table() {
    // MEDIUM: verify that base_url is stripped from [llm.stt] after migration.
    let src = r#"
[llm]

[[llm.providers]]
type = "openai"
name = "quality"
model = "gpt-5.4"

[llm.stt]
provider = "quality"
model = "whisper-1"
base_url = "https://api.openai.com/v1"
language = "en"
"#;
    let result = migrate_stt_to_provider(src).unwrap();
    let doc: toml_edit::DocumentMut = result.output.parse().unwrap();
    let stt = doc
        .get("llm")
        .and_then(toml_edit::Item::as_table)
        .and_then(|l| l.get("stt"))
        .and_then(toml_edit::Item::as_table)
        .unwrap();
    assert!(
        stt.get("model").is_none(),
        "model must be removed from [llm.stt]"
    );
    assert!(
        stt.get("base_url").is_none(),
        "base_url must be removed from [llm.stt]"
    );
}

#[test]
fn migrate_planner_model_to_provider_with_field() {
    let input = r#"
[orchestration]
enabled = true
planner_model = "gpt-4o"
max_tasks = 20
"#;
    let result = migrate_planner_model_to_provider(input).expect("migration must succeed");
    assert_eq!(result.changed_count, 1, "changed_count must be 1");
    assert!(
        !result.output.contains("planner_model = "),
        "planner_model key must be removed from output"
    );
    assert!(
        result.output.contains("# planner_provider"),
        "commented-out planner_provider entry must be present"
    );
    assert!(
        result.output.contains("gpt-4o"),
        "old value must appear in the comment"
    );
    assert!(
        result.output.contains("MIGRATED"),
        "comment must include MIGRATED marker"
    );
}

#[test]
fn migrate_planner_model_to_provider_no_op() {
    let input = r"
[orchestration]
enabled = true
max_tasks = 20
";
    let result = migrate_planner_model_to_provider(input).expect("migration must succeed");
    assert_eq!(
        result.changed_count, 0,
        "changed_count must be 0 when field is absent"
    );
    assert_eq!(
        result.output, input,
        "output must equal input when nothing to migrate"
    );
}

#[test]
fn migrate_eval_model_to_provider_with_field() {
    let input = r#"
[experiments]
enabled = true
eval_model = "claude-opus-4"
max_experiments = 20
"#;
    let result = migrate_eval_model_to_provider(input).expect("migration must succeed");
    assert_eq!(result.changed_count, 1, "changed_count must be 1");
    assert!(
        !result.output.contains("eval_model = "),
        "eval_model key must be removed from output"
    );
    assert!(
        result.output.contains("# eval_provider"),
        "commented-out eval_provider entry must be present"
    );
    assert!(
        result.output.contains("claude-opus-4"),
        "old value must appear in the comment"
    );
    assert!(
        result.output.contains("MIGRATED"),
        "comment must include MIGRATED marker"
    );
}

#[test]
fn migrate_eval_model_to_provider_no_op() {
    let input = r"
[experiments]
enabled = true
max_experiments = 20
";
    let result = migrate_eval_model_to_provider(input).expect("migration must succeed");
    assert_eq!(
        result.changed_count, 0,
        "changed_count must be 0 when field is absent"
    );
    assert_eq!(
        result.output, input,
        "output must equal input when nothing to migrate"
    );
}

#[test]
fn migrate_error_invalid_structure_formats_correctly() {
    // HIGH: verify that MigrateError::InvalidStructure exists, matches correctly, and
    // produces a human-readable message. The error path is triggered when the [llm] item
    // is present but cannot be obtained as a mutable table (defensive guard replacing the
    // previous .expect() calls that would have panicked).
    let err = MigrateError::InvalidStructure("test sentinel");
    assert_matches!(err, MigrateError::InvalidStructure(_), "variant must match");
    let msg = err.to_string();
    assert!(
        msg.contains("invalid TOML structure"),
        "error message must mention 'invalid TOML structure', got: {msg}"
    );
    assert!(
        msg.contains("test sentinel"),
        "message must include reason: {msg}"
    );
}

// ─── migrate_mcp_trust_levels ─────────────────────────────────────────────

#[test]
fn migrate_mcp_trust_levels_adds_trusted_to_entries_without_field() {
    let src = r#"
[mcp]
allowed_commands = ["npx"]

[[mcp.servers]]
id = "srv-a"
command = "npx"
args = ["-y", "some-mcp"]

[[mcp.servers]]
id = "srv-b"
command = "npx"
args = ["-y", "other-mcp"]
"#;
    let result = migrate_mcp_trust_levels(src).expect("migrate");
    assert_eq!(
        result.changed_count, 2,
        "both entries must get trust_level added"
    );
    assert!(
        result
            .sections_changed
            .contains(&"mcp.servers.trust_level".to_owned()),
        "sections_changed must report mcp.servers.trust_level"
    );
    // Both entries must now contain trust_level = "trusted"
    let occurrences = result.output.matches("trust_level = \"trusted\"").count();
    assert_eq!(
        occurrences, 2,
        "each entry must have trust_level = \"trusted\""
    );
}

#[test]
fn migrate_mcp_trust_levels_does_not_overwrite_existing_field() {
    let src = r#"
[[mcp.servers]]
id = "srv-a"
command = "npx"
trust_level = "sandboxed"
tool_allowlist = ["read_file"]

[[mcp.servers]]
id = "srv-b"
command = "npx"
"#;
    let result = migrate_mcp_trust_levels(src).expect("migrate");
    // Only srv-b has no trust_level, so only 1 entry should be updated
    assert_eq!(
        result.changed_count, 1,
        "only entry without trust_level gets updated"
    );
    // srv-a's sandboxed value must not be overwritten
    assert!(
        result.output.contains("trust_level = \"sandboxed\""),
        "existing trust_level must not be overwritten"
    );
    // srv-b gets trusted
    assert!(
        result.output.contains("trust_level = \"trusted\""),
        "entry without trust_level must get trusted"
    );
}

#[test]
fn migrate_mcp_trust_levels_no_mcp_section_is_noop() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_mcp_trust_levels(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_trust_levels_no_servers_is_noop() {
    let src = "[mcp]\nallowed_commands = [\"npx\"]\n";
    let result = migrate_mcp_trust_levels(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_trust_levels_all_entries_already_have_field_is_noop() {
    let src = r#"
[[mcp.servers]]
id = "srv-a"
trust_level = "trusted"

[[mcp.servers]]
id = "srv-b"
trust_level = "untrusted"
"#;
    let result = migrate_mcp_trust_levels(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
}

#[test]
fn migrate_database_url_adds_comment_when_absent() {
    let src = "[memory]\nsqlite_path = \"/tmp/zeph.db\"\n";
    let result = migrate_database_url(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.database_url".to_owned())
    );
    assert!(result.output.contains("# database_url = \"\""));
}

#[test]
fn migrate_database_url_is_noop_when_present() {
    let src =
        "[memory]\nsqlite_path = \"/tmp/zeph.db\"\ndatabase_url = \"postgres://localhost/zeph\"\n";
    let result = migrate_database_url(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_database_url_creates_memory_section_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_database_url(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# database_url = \"\""));
}

// ── migrate_agent_budget_hint tests (#2267) ───────────────────────────────

#[test]
fn migrate_agent_budget_hint_adds_comment_to_existing_agent_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_agent_budget_hint(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("budget_hint_enabled"));
    assert!(
        result
            .sections_changed
            .contains(&"agent.budget_hint_enabled".to_owned())
    );
}

#[test]
fn migrate_agent_budget_hint_no_agent_section_is_noop() {
    let src = "[llm]\nmodel = \"gpt-4o\"\n";
    let result = migrate_agent_budget_hint(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_agent_budget_hint_already_present_is_noop() {
    let src = "[agent]\nname = \"Zeph\"\nbudget_hint_enabled = true\n";
    let result = migrate_agent_budget_hint(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_agent_time_reminder tests (#6361) ─────────────────────────────

#[test]
fn migrate_agent_time_reminder_adds_comment_to_existing_agent_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_agent_time_reminder(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("time_reminder_enabled"));
    assert!(result.output.contains("time_reminder_interval_requests"));
    assert!(
        result
            .sections_changed
            .contains(&"agent.time_reminder_enabled".to_owned())
    );
}

#[test]
fn migrate_agent_time_reminder_no_agent_section_is_noop() {
    let src = "[llm]\nmodel = \"gpt-4o\"\n";
    let result = migrate_agent_time_reminder(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_agent_time_reminder_already_present_is_noop() {
    let src = "[agent]\nname = \"Zeph\"\ntime_reminder_enabled = true\n";
    let result = migrate_agent_time_reminder(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_telemetry_config_empty_config_appends_comment_block() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_telemetry_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert_eq!(result.sections_changed, vec!["telemetry"]);
    assert!(
        result.output.contains("# [telemetry]"),
        "expected commented-out [telemetry] block in output"
    );
    assert!(
        result.output.contains("enabled = false"),
        "expected enabled = false in telemetry comment block"
    );
}

#[test]
fn migrate_telemetry_config_existing_section_is_noop() {
    let src = "[agent]\nname = \"Zeph\"\n\n[telemetry]\nenabled = true\n";
    let result = migrate_telemetry_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_telemetry_config_existing_comment_is_noop() {
    // Idempotency: if the comment block was already added, don't append again.
    let src = "[agent]\nname = \"Zeph\"\n\n# [telemetry]\n# enabled = false\n";
    let result = migrate_telemetry_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_otel_filter tests (#2997) ─────────────────────────────────────

#[test]
fn migrate_otel_filter_already_present_is_noop() {
    // Real key present — must not modify.
    let src = "[telemetry]\nenabled = true\notel_filter = \"debug\"\n";
    let result = migrate_otel_filter(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_otel_filter_commented_key_is_noop() {
    // Commented-out key already present — idempotent.
    let src = "[telemetry]\nenabled = true\n# otel_filter = \"info\"\n";
    let result = migrate_otel_filter(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_otel_filter_no_telemetry_section_is_noop() {
    // [telemetry] absent — must not inject into wrong location.
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_otel_filter(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
    assert!(!result.output.contains("otel_filter"));
}

#[test]
fn migrate_otel_filter_injects_within_telemetry_section() {
    let src = "[telemetry]\nenabled = true\n\n[agent]\nname = \"Zeph\"\n";
    let result = migrate_otel_filter(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert_eq!(result.sections_changed, vec!["telemetry.otel_filter"]);
    assert!(
        result.output.contains("otel_filter"),
        "otel_filter comment must appear"
    );
    // Comment must appear before [agent] — i.e., within the telemetry section.
    let otel_pos = result
        .output
        .find("otel_filter")
        .expect("otel_filter present");
    let agent_pos = result.output.find("[agent]").expect("[agent] present");
    assert!(
        otel_pos < agent_pos,
        "otel_filter comment should appear before [agent] section"
    );
}

#[test]
fn sandbox_migration_adds_commented_section_when_absent() {
    let src = "[agent]\nname = \"Z\"\n";
    let result = migrate_sandbox_config(src).expect("migrate sandbox");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [tools.sandbox]"));
    assert!(result.output.contains("# profile = \"workspace\""));
}

#[test]
fn sandbox_migration_noop_when_section_present() {
    let src = "[tools.sandbox]\nenabled = true\n";
    let result = migrate_sandbox_config(src).expect("migrate sandbox");
    assert_eq!(result.changed_count, 0);
}

#[test]
fn sandbox_migration_noop_when_dotted_key_present() {
    let src = "[tools]\nsandbox = { enabled = true }\n";
    let result = migrate_sandbox_config(src).expect("migrate sandbox");
    assert_eq!(result.changed_count, 0);
}

#[test]
fn sandbox_migration_false_positive_comment_does_not_block() {
    // Comments mentioning tools.sandbox must NOT suppress insertion.
    let src = "# tools.sandbox was planned for #3070\n[agent]\nname = \"Z\"\n";
    let result = migrate_sandbox_config(src).expect("migrate sandbox");
    assert_eq!(result.changed_count, 1);
}

#[test]
fn embedded_default_mentions_tools_sandbox() {
    let default_src = include_str!("../../config/default.toml");
    assert!(
        default_src.contains("tools.sandbox"),
        "embedded default.toml must include tools.sandbox for ConfigMigrator discovery"
    );
}

#[test]
fn sandbox_migration_idempotent_on_own_output() {
    let base = "[agent]\nmodel = \"test\"\n";
    let first = migrate_sandbox_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_sandbox_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_agent_budget_hint_idempotent_on_commented_output() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_agent_budget_hint(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_agent_budget_hint(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_forgetting_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_forgetting_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_forgetting_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_memory_type_aware_compose_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_memory_type_aware_compose_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [memory.type_aware_compose]"));
    assert!(first.output.contains("# enabled = false"));
    let second = migrate_memory_type_aware_compose_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_memory_type_aware_compose_config_noop_when_memory_section_absent() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_type_aware_compose_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_type_aware_compose_config_noop_when_active_section_present() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n\n[memory.type_aware_compose]\nenabled = true\n";
    let result = migrate_memory_type_aware_compose_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

// ── Step 92 — migrate_memory_store_config (spec-080, #6363) ──────────────

#[test]
fn migrate_memory_store_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_memory_store_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [memory.store]"));
    assert!(first.output.contains("# enabled = false"));
    let second = migrate_memory_store_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_memory_store_config_noop_when_memory_section_absent() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_store_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_store_config_noop_when_active_section_present() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n\n[memory.store]\nenabled = true\n";
    let result = migrate_memory_store_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

// ── Step 109 — migrate_memory_store_max_namespace_rows (issue #6774) ──────────

#[test]
fn migrate_memory_store_max_namespace_rows_inserts_when_active_section_present() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n\n[memory.store]\nenabled = true\n";
    let result = migrate_memory_store_max_namespace_rows(base).unwrap();
    assert_eq!(result.changed_count, 1);
    let doc: toml_edit::DocumentMut = result.output.parse().expect("valid TOML");
    assert_eq!(
        doc["memory"]["store"]["max_namespace_rows"].as_integer(),
        Some(256)
    );
}

#[test]
fn migrate_memory_store_max_namespace_rows_noop_when_section_absent() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let result = migrate_memory_store_max_namespace_rows(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_store_max_namespace_rows_noop_when_section_only_commented() {
    // The commented advisory block Step 92 appends (or a hand-copied config/default.toml
    // example) must not be mistaken for an active section.
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n\n\
                # [memory.store]\n# enabled = false\n# max_namespace_rows = 256\n";
    let result = migrate_memory_store_max_namespace_rows(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_store_max_namespace_rows_noop_when_key_already_present() {
    let base = "[memory.store]\nenabled = true\nmax_namespace_rows = 512\n";
    let result = migrate_memory_store_max_namespace_rows(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_store_max_namespace_rows_ignores_commented_key_under_active_section() {
    // A commented `# max_namespace_rows = ...` line under an otherwise-active [memory.store]
    // (e.g. copied from config/default.toml's example) is invisible to toml_edit and must not
    // block the insertion of a real, active key.
    let base = "[memory.store]\nenabled = true\n# max_namespace_rows = 256\n";
    let result = migrate_memory_store_max_namespace_rows(base).unwrap();
    assert_eq!(result.changed_count, 1);
    let doc: toml_edit::DocumentMut = result.output.parse().expect("valid TOML");
    assert_eq!(
        doc["memory"]["store"]["max_namespace_rows"].as_integer(),
        Some(256)
    );
}

#[test]
fn migrate_memory_store_max_namespace_rows_idempotent() {
    let base = "[memory.store]\nenabled = true\n";
    let once = migrate_memory_store_max_namespace_rows(base).unwrap();
    let twice = migrate_memory_store_max_namespace_rows(&once.output).unwrap();
    assert_eq!(twice.changed_count, 0);
    assert_eq!(twice.output, once.output);
}

/// SC-003-style wire-X guard (mirrors `full_registry_adds_max_spawns_per_session_to_legacy_agents_config`
/// below): proves `MigrateMemoryStoreMaxNamespaceRows` is actually reachable through
/// `MIGRATIONS`, not merely a correct free function nobody calls.
#[test]
fn full_registry_adds_max_namespace_rows_to_legacy_store_config() {
    let legacy = "[memory.store]\nenabled = true\n";
    let mut current = legacy.to_owned();
    for m in MIGRATIONS.iter() {
        current = m
            .apply(&current)
            .expect("registry migration must not fail")
            .output;
    }
    let doc: toml_edit::DocumentMut = current.parse().expect("migrated output must be valid TOML");
    assert_eq!(
        doc["memory"]["store"]["max_namespace_rows"].as_integer(),
        Some(256),
        "MIGRATIONS must add an active (non-commented) key, got: {current}"
    );
}

// ── Step 103 — migrate_memory_consent_gate_config (issue #6490, MemGhost) ──────────

#[test]
fn migrate_memory_consent_gate_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_memory_consent_gate_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [memory.consent_gate]"));
    assert!(first.output.contains("# enabled = true"));
    let second = migrate_memory_consent_gate_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_memory_consent_gate_config_noop_when_memory_section_absent() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_consent_gate_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_consent_gate_config_noop_when_active_section_present() {
    let base =
        "[memory]\ndb_path = \"~/.zeph/memory.db\"\n\n[memory.consent_gate]\nenabled = false\n";
    let result = migrate_memory_consent_gate_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

// ── Step 94 — migrate_session_resume_config (spec-068 §13, §18, #6420) ──────────────

#[test]
fn migrate_session_resume_config_appends_advisory_block() {
    let base = "[session]\nenabled = true\n";
    let result = migrate_session_resume_config(base).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [session.resume]"));
    assert!(result.output.contains("# show_banner = true"));
    assert!(result.output.contains("# expand_default_lines = 20"));
}

#[test]
fn migrate_session_resume_config_idempotent_on_commented_output() {
    let base = "[session]\nenabled = true\n";
    let first = migrate_session_resume_config(base).unwrap();
    let second = migrate_session_resume_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_session_resume_config_noop_when_active_section_present() {
    let base = "[session]\nenabled = true\n\n[session.resume]\nshow_banner = false\n";
    let result = migrate_session_resume_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

// ── Step 88 — migrate_orchestration_idle_timeout (spec-075-orchestration-node-control-parity, #6021) ──

#[test]
fn step_88_injects_idle_timeout_when_orchestration_present() {
    let src = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_idle_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("default_idle_timeout_secs"),
        "advisory comment must be injected"
    );
    assert_eq!(
        result.sections_changed,
        vec!["orchestration.default_idle_timeout_secs"]
    );
}

#[test]
fn step_88_noop_when_no_orchestration_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_orchestration_idle_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_88_noop_when_key_already_present() {
    let src = "[orchestration]\ndefault_idle_timeout_secs = 60\n";
    let result = migrate_orchestration_idle_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_88_idempotent_on_commented_output() {
    let base = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_idle_timeout(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_orchestration_idle_timeout(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

// ── Step 93 — migrate_orchestration_whole_plan_verifier_timeout (#6379) ──

#[test]
fn step_93_injects_whole_plan_verifier_timeout_when_orchestration_present() {
    let src = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_whole_plan_verifier_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("whole_plan_verifier_timeout_secs"),
        "advisory comment must be injected"
    );
    assert_eq!(
        result.sections_changed,
        vec!["orchestration.whole_plan_verifier_timeout_secs"]
    );
}

#[test]
fn step_93_noop_when_no_orchestration_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_orchestration_whole_plan_verifier_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_93_noop_when_key_already_present() {
    let src = "[orchestration]\nwhole_plan_verifier_timeout_secs = 300\n";
    let result = migrate_orchestration_whole_plan_verifier_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_93_idempotent_on_commented_output() {
    let base = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_whole_plan_verifier_timeout(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_orchestration_whole_plan_verifier_timeout(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

// ── Step 90 — migrate_overflow_max_per_call_override (#3079) ──────────────

#[test]
fn step_90_adds_max_per_call_override_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_overflow_max_per_call_override(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"tools.overflow.max_per_call_override".to_owned()),
        "sections_changed must include 'tools.overflow.max_per_call_override'"
    );
    assert!(
        result.output.contains("max_per_call_override"),
        "output must contain max_per_call_override"
    );
    assert!(
        result.output.contains("[tools.overflow]"),
        "output must reference [tools.overflow]"
    );
}

#[test]
fn step_90_noop_when_max_per_call_override_present() {
    let src = "[tools.overflow]\nmax_per_call_override = 131072\n";
    let result = migrate_overflow_max_per_call_override(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_90_idempotent_on_own_output() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_overflow_max_per_call_override(src).expect("migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_overflow_max_per_call_override(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must be unchanged on second run"
    );
}

#[test]
fn migrate_orchestration_ensemble_idempotent_on_commented_output() {
    let base = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_ensemble(base).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [orchestration.ensemble]"));
    assert!(first.output.contains("# enabled = false"));
    assert!(first.output.contains("# verify = false"));
    let second = migrate_orchestration_ensemble(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_orchestration_ensemble_noop_when_orchestration_section_absent() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_orchestration_ensemble(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_orchestration_ensemble_noop_when_active_section_present() {
    let base = "[orchestration]\nenabled = true\n\n[orchestration.ensemble]\nenabled = true\n";
    let result = migrate_orchestration_ensemble(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_orchestration_ensemble_sections_changed_reports_key() {
    let base = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_ensemble(base).unwrap();
    assert_eq!(result.sections_changed, vec!["orchestration.ensemble"]);
}

#[test]
fn migrate_orchestration_command_config_idempotent_on_commented_output() {
    let base = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_command_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [orchestration.command]"));
    assert!(first.output.contains("# enabled = false"));
    assert!(first.output.contains("# max_handoffs = 16"));
    let second = migrate_orchestration_command_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_orchestration_command_config_noop_when_orchestration_section_absent() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_orchestration_command_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_orchestration_command_config_noop_when_active_section_present() {
    let base = "[orchestration]\nenabled = true\n\n[orchestration.command]\nenabled = true\n";
    let result = migrate_orchestration_command_config(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_orchestration_command_config_sections_changed_reports_key() {
    let base = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_command_config(base).unwrap();
    assert_eq!(result.sections_changed, vec!["orchestration.command"]);
}

#[test]
fn migrate_microcompact_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_microcompact_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_microcompact_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_autodream_config_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_autodream_config(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_autodream_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_compression_predictor_strips_active_section() {
    let base = "[memory]\ndb_path = \"test\"\n[memory.compression.predictor]\nenabled = false\nmin_samples = 10\n[memory.other]\nfoo = 1\n";
    let result = migrate_compression_predictor_config(base).unwrap();
    assert!(!result.output.contains("[memory.compression.predictor]"));
    assert!(!result.output.contains("min_samples"));
    assert!(result.output.contains("[memory.other]"));
    assert_eq!(result.changed_count, 1);
}

#[test]
fn migrate_compression_predictor_strips_commented_section() {
    let base = "[memory]\ndb_path = \"test\"\n# [memory.compression.predictor]\n# enabled = false\n[memory.other]\nfoo = 1\n";
    let result = migrate_compression_predictor_config(base).unwrap();
    assert!(!result.output.contains("compression.predictor"));
    assert!(result.output.contains("[memory.other]"));
}

#[test]
fn migrate_compression_predictor_idempotent() {
    let base = "[memory]\ndb_path = \"test\"\n[memory.compression.predictor]\nenabled = false\n[memory.other]\nfoo = 1\n";
    let first = migrate_compression_predictor_config(base).unwrap();
    let second = migrate_compression_predictor_config(&first.output).unwrap();
    assert_eq!(second.output, first.output);
    assert_eq!(second.changed_count, 0);
}

#[test]
fn migrate_compression_predictor_noop_when_absent() {
    let base = "[memory]\ndb_path = \"test\"\n";
    let result = migrate_compression_predictor_config(base).unwrap();
    assert_eq!(result.output, base);
    assert_eq!(result.changed_count, 0);
}

#[test]
fn migrate_database_url_idempotent_on_commented_output() {
    let base = "[memory]\ndb_path = \"~/.zeph/memory.db\"\n";
    let first = migrate_database_url(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_database_url(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_shell_transactional_idempotent_on_commented_output() {
    let base = "[tools]\n[tools.shell]\nallow_list = []\n";
    let first = migrate_shell_transactional(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_shell_transactional(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_otel_filter_idempotent_on_commented_output() {
    let base = "[telemetry]\nenabled = true\n";
    let first = migrate_otel_filter(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_otel_filter(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn config_migrator_does_not_suppress_duplicate_key_across_sections() {
    let migrator = ConfigMigrator::new();
    let src = "[telemetry]\nenabled = true\n\n[security]\n[security.content_isolation]\n";
    let result = migrator.migrate(src).expect("migrate");
    let sec_body_start = result
        .output
        .find("[security.content_isolation]")
        .unwrap_or(0);
    let sec_body = &result.output[sec_body_start..];
    let next_header = sec_body[1..].find("\n[").map_or(sec_body.len(), |p| p + 1);
    let sec_slice = &sec_body[..next_header];
    assert!(
        sec_slice.contains("# enabled"),
        "[security.content_isolation] body must contain `# enabled` hint; got: {sec_slice:?}"
    );
}

#[test]
fn config_migrator_idempotent_on_realistic_config() {
    let base = r#"
[agent]
name = "Zeph"

[memory]
db_path = "~/.zeph/memory.db"
soft_compaction_threshold = 0.6

[index]
max_chunks = 12

[tools]
[tools.shell]
allow_list = []

[telemetry]
enabled = false

[security]
[security.content_isolation]
enabled = true
"#;
    let migrator = ConfigMigrator::new();
    let first = migrator.migrate(base).expect("first migrate");
    let second = migrator.migrate(&first.output).expect("second migrate");
    assert_eq!(
        second.changed_count, 0,
        "second run of ConfigMigrator::migrate must add 0 entries, got {}",
        second.changed_count
    );
    assert_eq!(
        first.output, second.output,
        "output must be identical on second run"
    );
    for line in first.output.lines() {
        if line.starts_with('[') && !line.starts_with("[[") {
            assert!(
                !line.contains('#'),
                "section header must not have inline comment: {line:?}"
            );
        }
    }
}

#[test]
fn migrate_claude_prompt_cache_ttl_1h_survives() {
    let src = r#"
[llm]
provider = "claude"

[llm.cloud]
model = "claude-sonnet-5"
prompt_cache_ttl = "1h"
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        result.output.contains("prompt_cache_ttl = \"1h\""),
        "1h TTL must be preserved in migrated output:\n{}",
        result.output
    );
}

#[test]
fn migrate_claude_prompt_cache_ttl_ephemeral_suppressed() {
    let src = r#"
[llm]
provider = "claude"

[llm.cloud]
model = "claude-sonnet-5"
prompt_cache_ttl = "ephemeral"
"#;
    let result = migrate_llm_to_providers(src).expect("migrate");
    assert!(
        !result.output.contains("prompt_cache_ttl"),
        "ephemeral TTL must be suppressed (M2 idempotency guard):\n{}",
        result.output
    );
}

#[test]
fn migrate_claude_prompt_cache_ttl_1h_idempotent() {
    let src = r#"
[[llm.providers]]
type = "claude"
model = "claude-sonnet-5"
prompt_cache_ttl = "1h"
"#;
    let migrator = ConfigMigrator::new();
    let first = migrator.migrate(src).expect("first migrate");
    let second = migrator.migrate(&first.output).expect("second migrate");
    assert_eq!(
        first.output, second.output,
        "migration must be idempotent when prompt_cache_ttl = \"1h\" already present"
    );
}

// ── migrate_session_recap_config ──────────────────────────────────────────

#[test]
fn migrate_session_recap_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_session_recap_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"session.recap".to_owned())
    );
    assert!(result.output.contains("# [session.recap]"));
    assert!(result.output.contains("on_resume = true"));
}

#[test]
fn migrate_session_recap_idempotent_on_commented_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [session.recap]\n# on_resume = true\n";
    let result = migrate_session_recap_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_session_recap_idempotent_on_active_section() {
    let src = "[agent]\nname = \"Zeph\"\n[session.recap]\non_resume = false\n";
    let result = migrate_session_recap_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_mcp_elicitation_config ────────────────────────────────────────

#[test]
fn migrate_mcp_elicitation_adds_keys_when_absent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let result = migrate_mcp_elicitation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"mcp.elicitation".to_owned())
    );
    assert!(result.output.contains("# elicitation_enabled = false"));
    assert!(result.output.contains("# elicitation_timeout = 120"));
}

#[test]
fn migrate_mcp_elicitation_idempotent_when_key_present() {
    let src = "[mcp]\nelicitation_enabled = true\n";
    let result = migrate_mcp_elicitation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_elicitation_skips_when_no_mcp_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_mcp_elicitation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_elicitation_skips_on_commented_mcp_header() {
    // A commented `# [mcp]` header (e.g. written by the ConfigMigrator catch-all pass
    // when the whole section was absent) must not be treated as an active section —
    // a naive substring check on "[mcp]\n" would match inside it and splice the
    // advisory comment into the middle of the commented block (#6018).
    let src = "# [mcp]\n# allowed_commands = []\n";
    let result = migrate_mcp_elicitation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_elicitation_run_twice_is_idempotent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let first = migrate_mcp_elicitation_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_mcp_elicitation_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(second.output, first.output);
}

// ── migrate_quality_config ────────────────────────────────────────────────

#[test]
fn migrate_quality_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_quality_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.sections_changed.contains(&"quality".to_owned()));
    assert!(result.output.contains("# [quality]"));
    assert!(result.output.contains("self_check = false"));
    assert!(result.output.contains("trigger = \"has_retrieval\""));
}

#[test]
fn migrate_quality_idempotent_on_commented_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [quality]\n# self_check = false\n";
    let result = migrate_quality_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_quality_idempotent_on_active_section() {
    let src = "[agent]\nname = \"Zeph\"\n[quality]\nself_check = true\n";
    let result = migrate_quality_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_acp_subagents_config ─────────────────────────────────────────

#[test]
fn migrate_acp_subagents_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_acp_subagents_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"acp.subagents".to_owned())
    );
    assert!(result.output.contains("# [acp.subagents]"));
    assert!(result.output.contains("enabled = false"));
}

#[test]
fn migrate_acp_subagents_idempotent_on_existing_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [acp.subagents]\n# enabled = false\n";
    let result = migrate_acp_subagents_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_acp_auth_clients_config ───────────────────────────────────────

#[test]
fn migrate_acp_auth_clients_adds_block_when_absent() {
    let src = "[acp]\nauth_token = \"legacy\"\n";
    let result = migrate_acp_auth_clients_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"acp.auth_clients".to_owned())
    );
    assert!(result.output.contains("# [[acp.auth_clients]]"));
    assert!(result.output.contains("token_vault_key"));
}

#[test]
fn migrate_acp_auth_clients_idempotent_on_existing_block() {
    let src = "[acp]\nauth_token = \"legacy\"\n# [[acp.auth_clients]]\n# id = \"x\"\n";
    let result = migrate_acp_auth_clients_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_acp_auth_clients_skipped_when_live_block_present() {
    let src =
        "[acp]\nauth_token = \"legacy\"\n[[acp.auth_clients]]\nid = \"alice\"\ntoken = \"t\"\n";
    let result = migrate_acp_auth_clients_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_hooks_permission_denied_config ────────────────────────────────

#[test]
fn migrate_hooks_permission_denied_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_hooks_permission_denied_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"hooks.permission_denied".to_owned())
    );
    assert!(result.output.contains("# [[hooks.permission_denied]]"));
    assert!(result.output.contains("ZEPH_TOOL"));
}

#[test]
fn migrate_hooks_permission_denied_idempotent_on_existing_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [[hooks.permission_denied]]\n# type = \"command\"\n";
    let result = migrate_hooks_permission_denied_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_memory_graph_config ───────────────────────────────────────────

#[test]
fn migrate_memory_graph_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_graph_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.graph.retrieval".to_owned())
    );
    assert!(result.output.contains("retrieval_strategy"));
    assert!(result.output.contains("# [memory.graph.beam_search]"));
}

#[test]
fn migrate_memory_graph_idempotent_on_existing_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [memory.graph.beam_search]\n# beam_width = 10\n";
    let result = migrate_memory_graph_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_scheduler_daemon_config ──────────────────────────────────────

#[test]
fn migrate_scheduler_daemon_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_scheduler_daemon_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"scheduler.daemon".to_owned())
    );
    assert!(result.output.contains("# [scheduler.daemon]"));
    assert!(result.output.contains("pid_file"));
    assert!(result.output.contains("tick_secs = 60"));
    assert!(result.output.contains("shutdown_grace_secs = 30"));
    assert!(result.output.contains("catch_up = true"));
}

#[test]
fn migrate_scheduler_daemon_idempotent_on_existing_block() {
    let src = "[agent]\nname = \"Zeph\"\n# [scheduler.daemon]\n# tick_secs = 60\n";
    let result = migrate_scheduler_daemon_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_memory_retrieval_config ──────────────────────────────────────

#[test]
fn migrate_memory_retrieval_adds_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_retrieval_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.retrieval".to_owned())
    );
    assert!(result.output.contains("# [memory.retrieval]"));
    assert!(result.output.contains("depth = 0"));
    assert!(result.output.contains("context_format"));
}

#[test]
fn migrate_memory_retrieval_idempotent_on_active_section() {
    let src = "[memory.retrieval]\ndepth = 40\n";
    let result = migrate_memory_retrieval_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_memory_retrieval_idempotent_on_commented_section() {
    let src = "[agent]\nname = \"Zeph\"\n# [memory.retrieval]\n# depth = 0\n";
    let result = migrate_memory_retrieval_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_memory_retrieval_query_bias ───────────────────────────────────

#[test]
fn migrate_memory_retrieval_query_bias_adds_comment_when_absent() {
    let src = "[memory.retrieval]\ndepth = 40\n";
    let result = migrate_memory_retrieval_query_bias(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.retrieval.query_bias_correction".to_owned())
    );
    assert!(result.output.contains("# query_bias_correction = true"));
}

#[test]
fn migrate_memory_retrieval_query_bias_skips_when_section_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_retrieval_query_bias(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_memory_retrieval_query_bias_idempotent_when_key_active() {
    let src = "[memory.retrieval]\ndepth = 40\nquery_bias_correction = true\n";
    let result = migrate_memory_retrieval_query_bias(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

/// Regression test for #6018: the guard previously used `starts_with` on trimmed lines,
/// which never matches the `#`-prefixed line this step actually writes, so the block was
/// re-appended on every run (same defect shape as the `[memory.hebbian]` steps fixed in
/// #5945).
#[test]
fn migrate_memory_retrieval_query_bias_run_twice_is_idempotent() {
    let src = "[memory.retrieval]\ndepth = 40\n";
    let first = migrate_memory_retrieval_query_bias(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_memory_retrieval_query_bias(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must not accumulate duplicate advisory blocks"
    );
    assert_eq!(
        second.output.matches("query_bias_correction").count(),
        1,
        "the key must appear exactly once"
    );
}

// ── acp PR4 migration ─────────────────────────────────────────────────────

#[test]
fn migrate_adds_pr4_acp_keys_commented() {
    let migrator = ConfigMigrator::new();
    let input = include_str!("../../tests/fixtures/acp_pr4_v0_19.toml");
    let out = migrator.migrate(input).expect("migrate");
    assert!(
        out.output.contains("# additional_directories = []"),
        "expected commented additional_directories; got:\n{}",
        out.output
    );
    assert!(
        out.output.contains("# auth_methods = [\"agent\"]"),
        "expected commented auth_methods; got:\n{}",
        out.output
    );
    assert!(
        out.output.contains("# message_ids_enabled = true"),
        "expected commented message_ids_enabled; got:\n{}",
        out.output
    );
}

// ── migrate_memory_reasoning_config ──────────────────────────────────────

#[test]
fn migrate_memory_reasoning_adds_block_when_absent() {
    let input = "[agent]\nmodel = \"gpt-4o\"\n";
    let result = migrate_memory_reasoning_config(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.reasoning".to_owned())
    );
    assert!(result.output.contains("# [memory.reasoning]"));
    assert!(result.output.contains("extraction_timeout_secs = 30"));
    assert!(result.output.contains("max_message_chars = 2000"));
}

#[test]
fn migrate_memory_reasoning_idempotent_on_existing_block() {
    let input = "[agent]\nmodel = \"gpt-4o\"\n# [memory.reasoning]\n# enabled = false\n";
    let result = migrate_memory_reasoning_config(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, input);
}

// ── migrate_hooks_turn_complete_config ────────────────────────────────────

#[test]
fn migrate_hooks_turn_complete_adds_block_when_absent() {
    let input = "[agent]\nmodel = \"gpt-4o\"\n";
    let result = migrate_hooks_turn_complete_config(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"hooks.turn_complete".to_owned())
    );
    assert!(result.output.contains("# [[hooks.turn_complete]]"));
    assert!(result.output.contains("ZEPH_TURN_PREVIEW"));
    assert!(result.output.contains("timeout_secs = 3"));
}

#[test]
fn migrate_hooks_turn_complete_idempotent_on_existing_block() {
    let input =
        "[agent]\nmodel = \"gpt-4o\"\n# [[hooks.turn_complete]]\n# command = \"echo done\"\n";
    let result = migrate_hooks_turn_complete_config(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, input);
}

// ── migrate_focus_auto_consolidate_min_window ──────────────────────────────

/// S5: the comment must land inside [agent.focus], not after a subsequent section.
#[test]
fn migrate_focus_auto_consolidate_injects_inside_section() {
    let input = "[agent.focus]\nenabled = true\n\n[other]\nfoo = 1\n";
    let result = migrate_focus_auto_consolidate_min_window(input).unwrap();
    assert_eq!(result.changed_count, 1);
    let comment_pos = result
        .output
        .find("auto_consolidate_min_window")
        .expect("comment must be present");
    let other_pos = result
        .output
        .find("[other]")
        .expect("[other] must be present");
    assert!(
        comment_pos < other_pos,
        "auto_consolidate_min_window comment must appear before [other] section"
    );
}

#[test]
fn migrate_focus_auto_consolidate_idempotent() {
    let input = "[agent.focus]\nenabled = true\nauto_consolidate_min_window = 6\n";
    let result = migrate_focus_auto_consolidate_min_window(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn migrate_focus_auto_consolidate_noop_when_section_absent() {
    let input = "[agent]\nname = \"zeph\"\n";
    let result = migrate_focus_auto_consolidate_min_window(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn migrate_focus_auto_consolidate_noop_when_only_commented_section() {
    let input = "[agent]\n# [agent.focus]\n# enabled = false\n";
    let result = migrate_focus_auto_consolidate_min_window(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

// ── Migration registry ────────────────────────────────────────────────────

#[test]
fn registry_has_fifty_entries() {
    assert_eq!(MIGRATIONS.len(), 130);
}

/// Mirrors the SC-003 wire-X-into-registry check below for `MigrateTuiPanelSizing` (#6675):
/// a function that exists but is never pushed into `MIGRATIONS` would pass its own isolated
/// unit tests in `migrate/features.rs` while doing nothing for a real `--migrate-config` run.
#[test]
fn full_registry_adds_panel_sizing_advisory_to_legacy_tui_config() {
    let legacy = "[tui]\nmouse = false\n";
    let mut current = legacy.to_owned();
    for m in MIGRATIONS.iter() {
        current = m
            .apply(&current)
            .expect("registry migration must not fail")
            .output;
    }
    assert!(
        current.contains("# panel_sizing = \"auto\""),
        "MIGRATIONS must add the panel_sizing advisory comment, got: {current}"
    );
}

/// Wire-X-into-registry check for `MigrateAcpIdeMcpConfig` (#7081, #7082).
#[test]
fn full_registry_adds_acp_ide_mcp_advisory_to_legacy_acp_config() {
    let mut current = "[acp]\nenabled = true\n".to_owned();
    for m in MIGRATIONS.iter() {
        current = m
            .apply(&current)
            .expect("registry migration must not fail")
            .output;
    }
    assert!(
        current.contains("# [acp.ide_mcp]"),
        "MIGRATIONS must add the acp.ide_mcp advisory block, got: {current}"
    );
}

/// SC-003 (issue #6545): the isolated `migrate_agents_max_spawns_per_session` tests in
/// `migrate/subagent.rs` prove the function itself works, but not that it is actually wired
/// into `MIGRATIONS` — a function that exists but is never pushed into the registry (the
/// repo's recurring wire-X defect class) would pass those tests while silently doing nothing
/// for a real `--migrate-config` run.
///
/// Deliberately does **not** use `ConfigMigrator::migrate` — that type is the separate
/// catch-all reference-merge pass (`migrate/mod.rs`, diffs against the embedded
/// `config/default.toml` and appends missing keys as *commented-out* advisory lines via
/// `merge_table_commented`); it never reads `MIGRATIONS` at all. Using it here would pass even
/// if `MigrateAgentsMaxSpawnsPerSession` were never pushed into the registry — the catch-all
/// pass would still add `# max_spawns_per_session = 100` as a comment, and a naive
/// `str::contains` assertion cannot tell an active key from a commented one. Instead this
/// mirrors the real `--migrate-config` flow's first phase (`src/commands/migrate.rs`,
/// `handle_migrate_config`): fold `MIGRATIONS.iter()` over the input, then parse the result and
/// assert the key is present as an *active*, typed value — a parsed-document assertion cannot
/// match a comment, unlike a substring check.
#[test]
fn full_registry_adds_max_spawns_per_session_to_legacy_agents_config() {
    let legacy = "[agents]\nenabled = true\nmax_concurrent = 3\n";
    let mut current = legacy.to_owned();
    for m in MIGRATIONS.iter() {
        current = m
            .apply(&current)
            .expect("registry migration must not fail")
            .output;
    }
    let doc: toml_edit::DocumentMut = current.parse().expect("migrated output must be valid TOML");
    assert_eq!(
        doc["agents"]["max_spawns_per_session"].as_integer(),
        Some(100),
        "MIGRATIONS must add an active (non-commented) key, got: {current}"
    );
}

#[test]
fn registry_names_are_unique_and_non_empty() {
    let names: Vec<&str> = MIGRATIONS.iter().map(|m| m.name()).collect();
    for name in &names {
        assert!(!name.is_empty(), "migration name must not be empty");
    }
    let mut deduped = names.clone();
    deduped.sort_unstable();
    deduped.dedup();
    assert_eq!(deduped.len(), names.len(), "migration names must be unique");
}

#[test]
fn registry_is_idempotent_on_empty_input() {
    // `migrate_magic_docs_config` used to be excluded here under the assumption that a step
    // which only ever appends a commented block cannot be idempotent (comment text is not
    // parsed as TOML keys, so a presence check against parsed keys always fails). That
    // assumption was wrong: the fix is to additionally check for the step's own commented
    // output as plain text, the same pattern `migrate_skills_registry` and the other steps
    // fixed for #5945 use — no exclusion needed once that's in place.
    let mut toml = String::new();
    for m in MIGRATIONS.iter() {
        let result = m.apply(&toml).expect("registry migration must not fail");
        toml = result.output;
    }
    for m in MIGRATIONS.iter() {
        let result = m
            .apply(&toml)
            .expect("registry migration must not fail on second pass");
        assert_eq!(result.changed_count, 0, "{} is not idempotent", m.name());
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "registry_preserves_order_matches_dispatch keeps ordered steps together because they share state and control flow"
)] // a flat ordered list of every migration step name; grows by
// one line per new step and does not benefit from decomposition
fn registry_preserves_order_matches_dispatch() {
    // Names must follow the documented step order (steps 1–99).
    let expected = [
        "migrate_stt_to_provider",
        "migrate_planner_model_to_provider",
        "migrate_mcp_trust_levels",
        "migrate_agent_retry_to_tools_retry",
        "migrate_database_url",
        "migrate_shell_transactional",
        "migrate_agent_budget_hint",
        "migrate_forgetting_config",
        "migrate_compression_predictor_config",
        "migrate_microcompact_config",
        "migrate_autodream_config",
        "migrate_magic_docs_config",
        "migrate_telemetry_config",
        "migrate_supervisor_config",
        "migrate_otel_filter",
        "migrate_egress_config",
        "migrate_vigil_config",
        "migrate_sandbox_config",
        "migrate_sandbox_egress_filter",
        "migrate_orchestration_persistence",
        "migrate_session_recap_config",
        "migrate_mcp_elicitation_config",
        "migrate_quality_config",
        "migrate_acp_subagents_config",
        "migrate_hooks_permission_denied_config",
        "migrate_memory_graph_config",
        "migrate_scheduler_daemon_config",
        "migrate_memory_retrieval_config",
        "migrate_memory_reasoning_config",
        "migrate_memory_reasoning_judge_config",
        "migrate_memory_hebbian_config",
        "migrate_memory_hebbian_consolidation_config",
        "migrate_memory_hebbian_spread_config",
        "migrate_hooks_turn_complete_config",
        "migrate_focus_auto_consolidate_min_window",
        "migrate_session_provider_persistence",
        "migrate_memory_retrieval_query_bias",
        "migrate_memory_persona_config",
        "migrate_qdrant_api_key",
        "migrate_mcp_max_connect_attempts",
        "migrate_goals_config",
        "migrate_tools_compression_config",
        "migrate_orchestrator_provider",
        "migrate_provider_max_concurrent",
        "migrate_gonkagate_to_gonka",
        "migrate_cocoon_provider_notice",
        "migrate_trace_metadata",
        "migrate_five_signal_config",
        "migrate_embed_provider_rename",
        "migrate_mcp_retry_and_tool_timeout",
        "migrate_fidelity_timeout_defaults",
        "migrate_session_persist_provider_overrides",
        "migrate_cocoon_show_balance",
        "migrate_worktree_config",
        "migrate_worktree_git_timeout",
        "migrate_llm_stream_limits",
        "migrate_durable_config",
        "migrate_eval_model_to_provider",
        "migrate_caveman_config",
        "migrate_shell_checkpoints_config",
        "migrate_knowledge_config",
        "migrate_deep_link_config",
        "migrate_memory_graph_recall_include_imported",
        "migrate_policy_provider_and_utility_window",
        "migrate_tui_theme_config",
        "migrate_tui_theme_defaults",
        "migrate_tui_delights",
        "migrate_tui_mouse",
        "migrate_orchestration_asset_sensitivity",
        "migrate_session_persistence_config",
        "migrate_serve_config",
        "migrate_nli_config",
        "migrate_secret_masking_config",
        "migrate_pii_filter_names",
        "migrate_qdrant_timeout_secs",
        "migrate_utility_high_gain_tools",
        "migrate_acp_auth_clients_config",
        "migrate_skills_registry",
        "migrate_durable_shared_db",
        "migrate_skill_trust_require_check",
        "migrate_shadow_sentinel_config",
        "migrate_a2a_card_trust_config",
        "migrate_worktree_quota_fields",
        "migrate_a2a_server_remove_inert_fields",
        "migrate_memory_type_aware_compose_config",
        "migrate_orchestration_ensemble",
        "migrate_durable_stale_running_after_secs",
        "migrate_orchestration_idle_timeout",
        "migrate_mcp_media_config",
        "migrate_overflow_max_per_call_override",
        "migrate_orchestration_command_config",
        "migrate_memory_store_config",
        "migrate_orchestration_whole_plan_verifier_timeout",
        "migrate_session_resume_config",
        "migrate_agent_time_reminder",
        "migrate_search_config",
        "migrate_durable_key_rotation",
        "migrate_plugins_reputation_config",
        "migrate_durable_hwm_advisory",
        "migrate_integrity_config",
        "migrate_rate_limit_advisory",
        "migrate_agents_delegation_mode",
        "migrate_memory_consent_gate_config",
        "migrate_telegram_expandable_blockquote_config",
        "migrate_agents_max_spawns_per_session",
        "migrate_shell_risk_chain_window_turns",
        "migrate_tui_panel_sizing",
        "migrate_agents_peer_messaging_config",
        "migrate_memory_store_max_namespace_rows",
        "migrate_claude_compaction_trigger",
        "migrate_memory_context_layout",
        "migrate_skill_state_config",
        "migrate_correction_confidence_calibration",
        "migrate_goals_auto_check",
        "migrate_telegram_allowed_user_ids",
        "migrate_claude_speed",
        "migrate_acp_ide_mcp_config",
        "migrate_interaction_config",
        "migrate_retired_claude_sonnet_model",
        "migrate_agents_instructions",
        "migrate_security_provider_refs",
        "migrate_mcp_oauth_client_config",
        "migrate_acp_model_keys",
        "migrate_planner_max_tokens_default",
        "migrate_trajectory_tool_pairs",
        "migrate_unattended_confirmation",
        "migrate_trajectory_inheritance_factor",
        "migrate_pii_wizard_opt_out",
        "migrate_pii_ner_max_bytes",
        "migrate_acp_network_auto_approve",
    ];
    let actual: Vec<&str> = MIGRATIONS.iter().map(|m| m.name()).collect();
    assert_eq!(actual, expected);
}

// ── migrate_interaction_config (specs 090 / 091) ──────────────────────────────────────────

#[test]
fn interaction_config_appends_both_commented_blocks_when_parents_present() {
    let src = "[tools.shell]\ntimeout = 30\n\n[llm]\nrouting = \"none\"\n";
    let result = migrate_interaction_config(src).expect("migrate");
    assert_eq!(result.changed_count, 2);
    assert_eq!(
        result.sections_changed,
        vec!["tools.ask_user", "llm.cache_keepalive"]
    );
    assert!(result.output.contains("# [tools.ask_user]"));
    assert!(result.output.contains("# [llm.cache_keepalive]"));
    result
        .output
        .parse::<toml_edit::DocumentMut>()
        .expect("output stays valid TOML");
}

#[test]
fn interaction_config_noop_when_parents_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_interaction_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn interaction_config_noop_when_sections_already_active() {
    let src = "[tools.ask_user]\nenabled = true\n\n[llm.cache_keepalive]\nenabled = true\n";
    let result = migrate_interaction_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn interaction_config_idempotent_on_own_output() {
    let src = "[tools.shell]\ntimeout = 30\n\n[llm]\nrouting = \"none\"\n";
    let first = migrate_interaction_config(src).expect("first");
    let second = migrate_interaction_config(&first.output).expect("second");
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn full_registry_adds_interaction_blocks_to_legacy_config() {
    let mut current = "[tools.shell]\ntimeout = 30\n\n[llm]\nrouting = \"none\"\n".to_owned();
    for m in MIGRATIONS.iter() {
        current = m
            .apply(&current)
            .expect("registry migration must not fail")
            .output;
    }
    assert!(current.contains("# [tools.ask_user]"), "got: {current}");
    assert!(
        current.contains("# [llm.cache_keepalive]"),
        "got: {current}"
    );
}

// ── migrate_trace_metadata tests (#4160) ─────────────────────────────────

#[test]
fn migrate_trace_metadata_noop_when_already_present() {
    let src = "[telemetry]\nenabled = true\n\n[telemetry.trace_metadata]\n\"env\" = \"prod\"\n";
    let result = migrate_trace_metadata(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_trace_metadata_noop_when_no_telemetry_section() {
    let src = "[agent]\nmax_turns = 10\n";
    let result = migrate_trace_metadata(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_trace_metadata_injects_comment_when_telemetry_present() {
    let src = "[telemetry]\nenabled = true\nservice_name = \"zeph\"\n";
    let result = migrate_trace_metadata(src).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("trace_metadata"));
    assert!(
        result
            .sections_changed
            .contains(&"telemetry.trace_metadata".to_owned())
    );
    // Idempotent: running again is a no-op.
    let result2 = migrate_trace_metadata(&result.output).unwrap();
    assert_eq!(result2.changed_count, 0);
}

// ── migrate_qdrant_api_key tests (#3543) ─────────────────────────────────

#[test]
fn migrate_qdrant_api_key_adds_comment_when_absent() {
    let src = "[memory]\nqdrant_url = \"http://localhost:6334\"\n";
    let result = migrate_qdrant_api_key(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.qdrant_api_key".to_owned())
    );
    assert!(result.output.contains("# qdrant_api_key = \"\""));
}

#[test]
fn migrate_qdrant_api_key_is_noop_when_present() {
    let src =
        "[memory]\nqdrant_url = \"https://xyz.cloud.qdrant.io\"\nqdrant_api_key = \"secret\"\n";
    let result = migrate_qdrant_api_key(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_qdrant_api_key_creates_memory_section_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_qdrant_api_key(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# qdrant_api_key = \"\""));
}

#[test]
fn migrate_qdrant_api_key_idempotent_on_commented_output() {
    let base = "[memory]\nqdrant_url = \"http://localhost:6334\"\n";
    let first = migrate_qdrant_api_key(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_qdrant_api_key(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

// ── migrate_qdrant_timeout_secs tests ─────────────────────────────────────

#[test]
fn migrate_qdrant_timeout_secs_adds_comment_when_absent() {
    let src = "[memory]\nqdrant_url = \"http://localhost:6334\"\n";
    let result = migrate_qdrant_timeout_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.qdrant_timeout_secs".to_owned())
    );
    assert!(result.output.contains("# qdrant_timeout_secs = 10"));
}

#[test]
fn migrate_qdrant_timeout_secs_is_noop_when_present() {
    let src = "[memory]\nqdrant_url = \"http://localhost:6334\"\nqdrant_timeout_secs = 5\n";
    let result = migrate_qdrant_timeout_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_qdrant_timeout_secs_creates_memory_section_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_qdrant_timeout_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# qdrant_timeout_secs = 10"));
}

#[test]
fn migrate_qdrant_timeout_secs_idempotent_on_commented_output() {
    let base = "[memory]\nqdrant_url = \"http://localhost:6334\"\n";
    let first = migrate_qdrant_timeout_secs(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_qdrant_timeout_secs(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

// ── migrate_utility_high_gain_tools tests (#5659) ─────────────────────────

#[test]
fn migrate_utility_high_gain_tools_adds_comment_when_absent() {
    let src = "[tools.utility]\nenabled = false\nthreshold = 0.1\n";
    let result = migrate_utility_high_gain_tools(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"tools.utility.high_gain_tools".to_owned())
    );
    assert!(result.output.contains("# high_gain_tools = []"));
}

#[test]
fn migrate_utility_high_gain_tools_is_noop_when_present() {
    let src = "[tools.utility]\nhigh_gain_tools = [\"github_create_issue\"]\n";
    let result = migrate_utility_high_gain_tools(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.sections_changed, [] as [String; 0]);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_utility_high_gain_tools_appends_when_tools_utility_section_absent() {
    // Unlike migrate_qdrant_timeout_secs (step 75), this migration never parses the TOML
    // with toml_edit — it only string-matches "high_gain_tools" and appends a fully
    // commented-out block. Confirm this holds even when [tools.utility] is missing
    // entirely, and that the output remains valid TOML.
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_utility_high_gain_tools(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# high_gain_tools = []"));
    result
        .output
        .parse::<toml_edit::DocumentMut>()
        .expect("migrated output must remain valid TOML");
}

#[test]
fn migrate_utility_high_gain_tools_idempotent_on_commented_output() {
    let base = "[tools.utility]\nenabled = false\n";
    let first = migrate_utility_high_gain_tools(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_utility_high_gain_tools(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

// ── migrate_skills_registry tests (spec-045, #5869) ──────────────────────

#[test]
fn migrate_skills_registry_adds_commented_block_when_absent() {
    let src = "[skills]\npaths = []\n";
    let result = migrate_skills_registry(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert_eq!(result.sections_changed, vec!["skills.registry".to_owned()]);
    assert!(result.output.contains("# [skills.registry]"));
    result
        .output
        .parse::<toml_edit::DocumentMut>()
        .expect("migrated output must remain valid TOML");
}

#[test]
fn migrate_skills_registry_never_sets_enabled_true() {
    // A migration must never silently opt a config into a network-calling feature (NFR-001).
    let src = "[skills]\npaths = []\n";
    let result = migrate_skills_registry(src).expect("migrate");
    assert!(result.output.contains("# enabled = false"));
    assert!(!result.output.contains("enabled = true"));
}

#[test]
fn migrate_skills_registry_idempotent_on_commented_output() {
    let base = "[skills]\npaths = []\n";
    let first = migrate_skills_registry(base).unwrap();
    assert_eq!(first.changed_count, 1);
    let second = migrate_skills_registry(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must not double-append");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_skills_registry_idempotent_on_active_section() {
    let src = "[skills.registry]\nenabled = true\n";
    let result = migrate_skills_registry(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_skills_registry_works_without_skills_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_skills_registry(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [skills.registry]"));
}

#[test]
fn migrate_mcp_max_connect_attempts_adds_comment_when_absent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let result = migrate_mcp_max_connect_attempts(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("max_connect_attempts"),
        "output must mention max_connect_attempts"
    );
}

#[test]
fn migrate_mcp_max_connect_attempts_idempotent_when_present() {
    let src = "[mcp]\n# max_connect_attempts = 3\nallowed_commands = []\n";
    let result = migrate_mcp_max_connect_attempts(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not modify already-present key"
    );
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_max_connect_attempts_skips_when_no_mcp_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_mcp_max_connect_attempts(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_max_connect_attempts_skips_on_commented_mcp_header() {
    // Same anchor defect class as migrate_mcp_elicitation_config (#6018): a commented
    // `# [mcp]` header must not be treated as an active section.
    let src = "# [mcp]\n# allowed_commands = []\n";
    let result = migrate_mcp_max_connect_attempts(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_max_connect_attempts_run_twice_is_idempotent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let first = migrate_mcp_max_connect_attempts(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_mcp_max_connect_attempts(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(second.output, first.output);
}

// ── Step 50 — mcp startup_retry_backoff_ms and tool_timeout_secs ──────────────────────────────

#[test]
fn migrate_mcp_retry_and_tool_timeout_adds_both_keys_when_absent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let result = migrate_mcp_retry_and_tool_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("startup_retry_backoff_ms"),
        "output must include startup_retry_backoff_ms"
    );
    assert!(
        result.output.contains("tool_timeout_secs"),
        "output must include tool_timeout_secs"
    );
}

#[test]
fn migrate_mcp_retry_and_tool_timeout_idempotent_when_both_present() {
    let src = "[mcp]\n# startup_retry_backoff_ms = 1000\n# tool_timeout_secs = 60\n";
    let result = migrate_mcp_retry_and_tool_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_retry_and_tool_timeout_skips_when_no_mcp_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_mcp_retry_and_tool_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_retry_and_tool_timeout_skips_on_commented_mcp_header() {
    // Same anchor defect class as migrate_mcp_elicitation_config (#6018): a commented
    // `# [mcp]` header must not be treated as an active section.
    let src = "# [mcp]\n# allowed_commands = []\n";
    let result = migrate_mcp_retry_and_tool_timeout(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_mcp_retry_and_tool_timeout_run_twice_is_idempotent() {
    let src = "[mcp]\nallowed_commands = []\n";
    let first = migrate_mcp_retry_and_tool_timeout(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_mcp_retry_and_tool_timeout(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(second.output, first.output);
}

/// Regression test for #6018: a config that starts with no `[mcp]` section, run three
/// consecutive times through the full step registry, must stabilize by run 2 and never
/// re-append the elicitation/retry/timeout advisory keys.
#[test]
fn migrate_mcp_steps_full_pipeline_stabilizes_across_runs() {
    let mut out = "[agent]\nname = \"Zeph\"\n".to_owned();
    for _ in 0..3 {
        out = migrate_mcp_elicitation_config(&out)
            .expect("migrate")
            .output;
        out = migrate_mcp_max_connect_attempts(&out)
            .expect("migrate")
            .output;
        out = migrate_mcp_retry_and_tool_timeout(&out)
            .expect("migrate")
            .output;
    }
    assert_eq!(
        out.matches("elicitation_enabled").count(),
        0,
        "no active [mcp] section ever appears, so elicitation must never be injected"
    );
    assert_eq!(out.matches("max_connect_attempts").count(), 0);
    assert_eq!(out.matches("startup_retry_backoff_ms").count(), 0);

    // Now seed an active [mcp] section (as ConfigMigrator's catch-all pass would leave
    // behind before named steps run in the next `--migrate-config` invocation) and
    // confirm three more runs converge without duplicating any advisory block.
    out.push_str("\n[mcp]\nallowed_commands = []\n");
    let mut prev = String::new();
    for _ in 0..3 {
        out = migrate_mcp_elicitation_config(&out)
            .expect("migrate")
            .output;
        out = migrate_mcp_max_connect_attempts(&out)
            .expect("migrate")
            .output;
        out = migrate_mcp_retry_and_tool_timeout(&out)
            .expect("migrate")
            .output;
        if !prev.is_empty() {
            assert_eq!(out, prev, "pipeline must stabilize after the first pass");
        }
        prev = out.clone();
    }
    assert_eq!(out.matches("elicitation_enabled").count(), 1);
    assert_eq!(out.matches("max_connect_attempts").count(), 1);
    assert_eq!(out.matches("startup_retry_backoff_ms").count(), 1);
    assert_eq!(out.matches("tool_timeout_secs").count(), 1);
}

// ── Step 43 — orchestrator_provider ──────────────────────────────────────────────────────────

#[test]
fn step43_adds_orchestrator_provider_comment_when_absent() {
    let src = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_orchestrator_provider(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("orchestrator_provider"),
        "migration must inject orchestrator_provider hint"
    );
}

#[test]
fn step43_noop_when_orchestrator_provider_already_present() {
    let src = "[orchestration]\nenabled = true\norchestrator_provider = \"\"\n";
    let result = migrate_orchestration_orchestrator_provider(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not modify already-present key"
    );
    assert_eq!(result.output, src);
}

// ── Step 44 — max_concurrent per-provider ────────────────────────────────────────────────────

#[test]
fn step44_adds_max_concurrent_comment_when_providers_present() {
    let src = "[[llm.providers]]\nname = \"quality\"\ntype = \"openai\"\n";
    let result = migrate_provider_max_concurrent(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("max_concurrent"),
        "migration must inject max_concurrent hint"
    );
}

#[test]
fn step44_noop_when_max_concurrent_already_present() {
    let src = "[[llm.providers]]\nname = \"quality\"\nmax_concurrent = 4\n";
    let result = migrate_provider_max_concurrent(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not modify already-present key"
    );
    assert_eq!(result.output, src);
}

#[test]
fn step44_noop_when_no_providers_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_provider_max_concurrent(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── Step 45 — migrate_gonkagate_to_gonka ─────────────────────────────────

#[test]
fn step45_adds_advisory_comment_when_gonkagate_present() {
    let src = "[[llm.providers]]\ntype = \"compatible\"\nname = \"gonkagate\"\n";
    let result = migrate_gonkagate_to_gonka(src);
    assert!(result.changed_count > 0, "must detect gonkagate entry");
    assert!(
        result.output.contains("[migration] GonkaGate detected"),
        "advisory comment must be added"
    );
    // Comment must appear before the [[llm.providers]] table header, not inside it.
    let comment_pos = result
        .output
        .find("[migration] GonkaGate detected")
        .unwrap();
    let header_pos = result.output.find("[[llm.providers]]").unwrap();
    assert!(
        comment_pos < header_pos,
        "advisory comment must precede the [[llm.providers]] header"
    );
}

#[test]
fn step45_noop_when_no_gonkagate() {
    let src = "[[llm.providers]]\ntype = \"openai\"\nname = \"quality\"\n";
    let result = migrate_gonkagate_to_gonka(src);
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step45_does_not_double_insert_comment() {
    let src = "[[llm.providers]]\ntype = \"compatible\"\nname = \"gonkagate\"\n";
    let first = migrate_gonkagate_to_gonka(src);
    let second = migrate_gonkagate_to_gonka(&first.output);
    // Second run must not add another comment line.
    assert_eq!(second.changed_count, 0, "idempotent on second run");
}

// ── Step 46 — Cocoon provider notice ──────────────────────────────────────

#[test]
fn migrate_cocoon_noop_empty_config() {
    let src = "";
    let result = migrate_cocoon_provider_notice(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_cocoon_noop_existing_config() {
    let src = "[agent]\nname = \"zeph\"\n\n[[llm.providers]]\ntype = \"ollama\"\n";
    let result = migrate_cocoon_provider_notice(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_cocoon_idempotent() {
    let src = "[[llm.providers]]\ntype = \"cocoon\"\nname = \"tee\"\n";
    let first = migrate_cocoon_provider_notice(src).unwrap();
    let second = migrate_cocoon_provider_notice(&first.output).unwrap();
    assert_eq!(second.output, first.output);
    assert_eq!(second.changed_count, 0);
}

// ── migrate_five_signal_config tests (#4374) ─────────────────────────────

#[test]
fn migrate_five_signal_config_noop_when_already_present() {
    let src = "[memory]\nenabled = true\n\n[memory.five_signal]\nenabled = false\n";
    let result = migrate_five_signal_config(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_five_signal_config_noop_when_no_memory_section() {
    let src = "[agent]\nmax_turns = 10\n";
    let result = migrate_five_signal_config(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_five_signal_config_injects_comment_when_memory_present() {
    let src = "[memory]\nenabled = true\n";
    let result = migrate_five_signal_config(src).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("five_signal"));
    assert!(
        result
            .sections_changed
            .contains(&"memory.five_signal".to_owned())
    );
}

#[test]
fn migrate_five_signal_config_idempotent_on_commented_output() {
    let base = "[memory]\nenabled = true\n";
    let first = migrate_five_signal_config(base).unwrap();
    let second = migrate_five_signal_config(&first.output).unwrap();
    assert_eq!(second.output, first.output);
    assert_eq!(second.changed_count, 0);
}

// ── migrate_embed_provider_rename tests (#4480) ───────────────────────────

#[test]
fn migrate_embed_provider_rename_renames_all_four_keys() {
    let src = "\
[memory.semantic]\n\
embed_provider = \"ollama-embed\"\n\
\n\
[index]\n\
embed_provider = \"ollama-embed\"\n\
\n\
[llm.coe]\n\
embed_provider = \"\"\n\
\n\
[learning]\n\
trace_extraction_embed_provider = \"embed-fast\"\n";
    let result = migrate_embed_provider_rename(src).unwrap();
    assert_eq!(result.changed_count, 4);
    assert!(
        result
            .output
            .contains("embedding_provider = \"ollama-embed\"")
    );
    assert!(
        result
            .output
            .contains("trace_extraction_embedding_provider = \"embed-fast\"")
    );
    assert!(!result.output.contains("trace_extraction_embed_provider ="));
    assert!(!result.output.contains("\nembed_provider ="));
}

#[test]
fn migrate_embed_provider_rename_idempotent_on_own_output() {
    let src = "\
[memory.semantic]\n\
embed_provider = \"ollama-embed\"\n\
\n\
[learning]\n\
trace_extraction_embed_provider = \"embed-fast\"\n";
    let first = migrate_embed_provider_rename(src).unwrap();
    assert_eq!(first.changed_count, 2);
    let second = migrate_embed_provider_rename(&first.output).unwrap();
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_embed_provider_rename_noop_when_no_old_keys() {
    let src = "\
[memory.semantic]\n\
embedding_provider = \"ollama-embed\"\n\
\n\
[learning]\n\
trace_extraction_embedding_provider = \"embed-fast\"\n";
    let result = migrate_embed_provider_rename(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_embed_provider_rename_preserves_commented_lines() {
    // Lines starting with `#` must not be renamed — `trimmed.starts_with("embed_provider")`
    // is false when the line starts with `#`.
    let src = "# embed_provider = \"old-key\"  # this is a comment\n\
trace_extraction_embed_provider = \"live\"\n";
    let result = migrate_embed_provider_rename(src).unwrap();
    // Only the uncommented key is renamed.
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# embed_provider = \"old-key\""));
    assert!(
        result
            .output
            .contains("trace_extraction_embedding_provider = \"live\"")
    );
}

// ── migrate_fidelity_timeout_defaults tests (#4645, #4651) ───────────────

#[test]
fn migrate_fidelity_timeout_defaults_adds_both_comments_when_absent() {
    let src = "[memory.fidelity]\nenabled = true\n";
    let result = migrate_fidelity_timeout_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("embed_timeout_secs"));
    assert!(result.output.contains("compress_timeout_secs"));
    assert!(
        result
            .sections_changed
            .contains(&"memory.fidelity".to_owned())
    );
}

#[test]
fn migrate_fidelity_timeout_defaults_idempotent_when_both_present() {
    let src = "[memory.fidelity]\nembed_timeout_secs = 30\ncompress_timeout_secs = 30\n";
    let result = migrate_fidelity_timeout_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
}

#[test]
fn migrate_fidelity_timeout_defaults_skips_when_no_fidelity_section() {
    let src = "[agent]\nname = \"test\"\n";
    let result = migrate_fidelity_timeout_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_fidelity_timeout_defaults_adds_only_missing_key() {
    let src = "[memory.fidelity]\nenabled = true\nembed_timeout_secs = 60\n";
    let result = migrate_fidelity_timeout_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("compress_timeout_secs"));
    // embed_timeout_secs already present as a real key, must not be duplicated
    assert_eq!(
        result.output.matches("embed_timeout_secs").count(),
        1,
        "embed_timeout_secs must appear exactly once"
    );
}

// ── Step 53 — cocoon.show_balance advisory notice (#4649) ────────────────────────────────────

#[test]
fn migrate_cocoon_show_balance_adds_section_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_cocoon_show_balance(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("show_balance"),
        "output must mention show_balance"
    );
    assert!(
        result.output.contains("[cocoon]"),
        "output must contain [cocoon] section"
    );
}

#[test]
fn migrate_cocoon_show_balance_idempotent_when_key_present() {
    let src = "[cocoon]\n# show_balance = true\n";
    let result = migrate_cocoon_show_balance(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not modify config that already has show_balance"
    );
    assert_eq!(result.output, src);
}

#[test]
fn migrate_cocoon_show_balance_idempotent_when_active_key_present() {
    let src = "[cocoon]\nshow_balance = false\n";
    let result = migrate_cocoon_show_balance(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

// ── migrate_worktree_config tests (#4679) ────────────────────────────────

#[test]
fn step_54_inserts_worktree_section_on_fresh_config() {
    let input = "[agent]\nmax_turns = 10\n";
    let result = migrate_worktree_config(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("[worktree]"),
        "should insert [worktree] section"
    );
    assert!(
        result.output.contains("# enabled = false"),
        "should include default fields"
    );
}

#[test]
fn step_54_is_idempotent_when_worktree_present() {
    let input = "[worktree]\nenabled = true\n";
    let result = migrate_worktree_config(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(
        result.output.matches("[worktree]").count(),
        1,
        "should not duplicate [worktree]"
    );
}

#[test]
fn step_54_is_idempotent_when_worktree_commented() {
    // A `# [worktree]` line (commented-out header) counts as present — conservative.
    let input = "# [worktree]\n[agent]\nmax_turns = 10\n";
    let result = migrate_worktree_config(input).unwrap();
    assert_eq!(
        result.changed_count, 0,
        "commented [worktree] counts as present"
    );
}

#[test]
fn step_54_does_not_skip_when_worktree_in_value() {
    // Regression: `[worktree]` inside a string value must NOT suppress the migration.
    let input = "[agent]\ndescription = \"uses [worktree] isolation\"\n";
    let result = migrate_worktree_config(input).unwrap();
    assert_eq!(
        result.changed_count, 1,
        "[worktree] in a value must not suppress migration"
    );
    assert!(
        result.output.contains("# [worktree]"),
        "output should contain the inserted worktree comment block"
    );
}

// ── migrate_durable_config tests (spec-064, #4949) ───────────────────────

#[test]
fn step_57_inserts_durable_section_on_fresh_config() {
    let input = "[agent]\nmax_turns = 10\n";
    let result = migrate_durable_config(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("# [durable]"),
        "should insert commented [durable] section"
    );
    assert!(
        result.output.contains("# [durable.retention]"),
        "should include the retention sub-table"
    );
    assert!(
        result.output.contains("# enabled = false"),
        "durable migration is default-off"
    );
}

#[test]
fn step_57_is_idempotent_when_durable_present() {
    let input = "[durable]\nenabled = true\n";
    let result = migrate_durable_config(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(
        result.output.matches("[durable]").count(),
        1,
        "should not duplicate [durable]"
    );
}

#[test]
fn step_57_is_idempotent_across_repeated_runs() {
    let input = "[agent]\nmax_turns = 10\n";
    let once = migrate_durable_config(input).unwrap();
    let twice = migrate_durable_config(&once.output).unwrap();
    assert_eq!(
        twice.changed_count, 0,
        "second run must not re-insert the commented block"
    );
    assert_eq!(
        twice.output.matches("# [durable]").count(),
        1,
        "running twice must not duplicate the durable block"
    );
}

#[test]
fn step_57_does_not_skip_when_durable_in_value() {
    let input = "[agent]\ndescription = \"the [durable] layer\"\n";
    let result = migrate_durable_config(input).unwrap();
    assert_eq!(
        result.changed_count, 1,
        "[durable] in a value must not suppress migration"
    );
}

// ── migrate_worktree_git_timeout tests (#4704) ───────────────────────────

#[test]
fn step_55_inserts_git_timeout_comment_when_worktree_present() {
    let input = "[worktree]\nenabled = true\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("git_timeout_secs"),
        "should insert git_timeout_secs comment"
    );
    assert_eq!(result.sections_changed, vec!["worktree"]);
}

#[test]
fn step_55_is_noop_when_no_worktree_section() {
    let input = "[agent]\nmax_turns = 10\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn step_55_is_idempotent_when_git_timeout_already_present() {
    let input = "[worktree]\ngit_timeout_secs = 60\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn step_55_is_idempotent_when_git_timeout_commented() {
    let input = "[worktree]\n# git_timeout_secs = 30\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 0);
}

#[test]
fn step_55_handles_crlf_line_endings() {
    let input = "[worktree]\r\nenabled = true\r\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("git_timeout_secs"),
        "CRLF input should still receive the git_timeout_secs comment"
    );
}

// ── section_header_present tests (#4804) ────────────────────────────────

#[test]
fn section_header_present_exact_match() {
    assert!(section_header_present(
        "[worktree]\nenabled = true\n",
        "worktree"
    ));
}

#[test]
fn section_header_present_inline_comment() {
    assert!(section_header_present(
        "[worktree] # some comment\nenabled = true\n",
        "worktree"
    ));
}

#[test]
fn section_header_present_subtable_implies_parent() {
    assert!(section_header_present(
        "[worktree.git]\ntimeout = 30\n",
        "worktree"
    ));
}

#[test]
fn section_header_present_commented_header_returns_false() {
    assert!(!section_header_present(
        "# [worktree]\nenabled = true\n",
        "worktree"
    ));
}

#[test]
fn section_header_present_no_match() {
    assert!(!section_header_present(
        "[agent]\nmax_turns = 10\n",
        "worktree"
    ));
}

#[test]
fn section_header_present_does_not_match_value_containing_header() {
    // A TOML value like `path = "[worktree]"` must not trigger the guard.
    assert!(!section_header_present(
        "[agent]\npath = \"[worktree]\"\n",
        "worktree"
    ));
}

// ── step_55 regression tests for C1/S1/S2 ────────────────────────────────

#[test]
fn step_55_subtable_only_is_noop() {
    // C1 regression: `[worktree.git]` makes section_header_present return true,
    // but the regex cannot inject a comment after the subtable header —
    // the function must report changed_count=0.
    let input = "[worktree.git]\ntimeout = 30\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(
        result.changed_count, 0,
        "subtable-only header must be a no-op"
    );
    assert_eq!(result.output, input);
}

#[test]
fn step_55_inline_comment_header_gets_comment_injected() {
    // S1: `[worktree] # remark` is an active header — git_timeout_secs must be injected.
    let input = "[worktree] # remark\nenabled = true\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("git_timeout_secs"),
        "inline-comment header must still receive the git_timeout_secs comment"
    );
    assert!(
        result.output.contains("[worktree] # remark"),
        "original header line must be preserved"
    );
}

#[test]
fn step_55_value_substring_is_noop() {
    // S2: a value containing `[worktree]` must not be mistaken for the section header.
    let input = "[agent]\npath = \"[worktree]\"\n";
    let result = migrate_worktree_git_timeout(input).unwrap();
    assert_eq!(
        result.changed_count, 0,
        "value substring must not trigger replacement"
    );
    assert_eq!(result.output, input);
}

// ── migrate_worktree_quota_fields tests (#5924) ──────────────────────────

#[test]
fn step_83_inserts_quota_comments_when_worktree_present() {
    let input = "[worktree]\nenabled = true\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("max_worktrees"));
    assert!(result.output.contains("disk_quota_mb"));
    assert!(result.output.contains("auto_reconcile_secs"));
    assert!(result.output.contains("reconcile_on_startup"));
    assert_eq!(result.sections_changed, vec!["worktree"]);
}

#[test]
fn step_83_is_noop_when_no_worktree_section() {
    let input = "[agent]\nmax_turns = 10\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn step_83_is_idempotent_when_auto_reconcile_secs_already_present() {
    let input = "[worktree]\nauto_reconcile_secs = 3600\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, input);
}

#[test]
fn step_83_is_idempotent_when_quota_fields_commented() {
    let input = "[worktree]\n# auto_reconcile_secs = 3600\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(result.changed_count, 0);
}

#[test]
fn step_83_subtable_only_is_noop() {
    let input = "[worktree.git]\ntimeout = 30\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(
        result.changed_count, 0,
        "subtable-only header must be a no-op"
    );
    assert_eq!(result.output, input);
}

#[test]
fn step_83_handles_crlf_line_endings() {
    let input = "[worktree]\r\nenabled = true\r\n";
    let result = migrate_worktree_quota_fields(input).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("auto_reconcile_secs"));
}

// ── Step 59 — migrate_caveman_config (#5027) ─────────────────────────────────────────────────

#[test]
fn migrate_caveman_config_appends_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_caveman_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"caveman".to_owned()),
        "sections_changed must include 'caveman'"
    );
    assert!(
        result.output.contains("# [caveman]"),
        "output must contain commented-out [caveman] block"
    );
    assert!(
        result.output.contains("default_on"),
        "output must include the default_on key hint"
    );
}

#[test]
fn migrate_caveman_config_noop_when_caveman_section_present() {
    let src = "[agent]\nname = \"Zeph\"\n\n[caveman]\ndefault_on = false\n";
    let result = migrate_caveman_config(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not modify config already containing [caveman]"
    );
    assert_eq!(result.output, src);
}

#[test]
fn migrate_caveman_config_noop_when_commented_block_present() {
    let src = "[agent]\nname = \"Zeph\"\n\n# [caveman]\n# default_on = false\n";
    let result = migrate_caveman_config(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must be idempotent when commented block already present"
    );
    assert_eq!(result.output, src);
}

// ── migrate_knowledge_config tests (step 61, spec-067, #5017) ─────────────────────────────

#[test]
fn step_61_adds_knowledge_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_knowledge_config(src).unwrap();
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [knowledge]"));
}

#[test]
fn step_61_noop_when_knowledge_section_present() {
    let src = "[agent]\nname = \"Zeph\"\n[knowledge]\nmax_documents = 10\n";
    let result = migrate_knowledge_config(src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_61_noop_when_commented_knowledge_section_present() {
    let src = "[agent]\nname = \"Zeph\"\n# [knowledge]\n# max_documents = 0\n";
    let result = migrate_knowledge_config(src).unwrap();
    assert_eq!(result.changed_count, 0);
}

#[test]
fn step_61_idempotent_on_own_output() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_knowledge_config(src).unwrap();
    let second = migrate_knowledge_config(&first.output).unwrap();
    assert_eq!(
        second.changed_count, 0,
        "step_61 must be idempotent on its own output"
    );
}

// ── Step 62 — migrate_deep_link_config (#5011) ────────────────────────────────

#[test]
fn migrate_deep_link_adds_advisory_comment_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_deep_link_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"deep_link".to_owned()),
        "sections_changed should include 'deep_link'"
    );
    assert!(
        result.output.contains("# [deep_link]"),
        "output should contain commented [deep_link] advisory block"
    );
}

#[test]
fn migrate_deep_link_is_idempotent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_deep_link_config(src).expect("first migration");
    assert_eq!(first.changed_count, 1);

    let second = migrate_deep_link_config(&first.output).expect("second migration");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must be unchanged on second run"
    );
}

// ── Step 64 — migrate_policy_provider_and_utility_window (#5067) ─────────────

#[test]
fn migrate_policy_provider_and_utility_window_adds_both_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_policy_provider_and_utility_window(src).expect("migrate");
    assert_eq!(result.changed_count, 2);
    assert!(
        result.output.contains("# policy_provider"),
        "must add policy_provider comment"
    );
    assert!(
        result.output.contains("# utility_window"),
        "must add utility_window comment"
    );
    assert!(
        result.output.contains("# [tools.policy]"),
        "must reference [tools.policy] section"
    );
    assert!(
        result.output.contains("# [tools.utility]"),
        "must reference [tools.utility] section (not tools.utility_scoring)"
    );
    assert!(
        !result.output.contains("utility_scoring"),
        "must not emit [tools.utility_scoring] — wrong section name"
    );
}

#[test]
fn migrate_policy_provider_and_utility_window_idempotent_when_both_present() {
    let src = "[tools.policy]\npolicy_provider = \"\"\n[tools.utility]\nutility_window = 0\n";
    let result = migrate_policy_provider_and_utility_window(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(
        result.output, src,
        "output must be unchanged when both already present"
    );
}

#[test]
fn migrate_policy_provider_and_utility_window_adds_only_missing_field() {
    let src = "[tools.policy]\npolicy_provider = \"\"\n";
    let result = migrate_policy_provider_and_utility_window(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("# utility_window"),
        "must add utility_window comment"
    );
    assert_eq!(
        result.output.matches("policy_provider").count(),
        1,
        "must not duplicate policy_provider"
    );
}

#[test]
fn migrate_policy_provider_and_utility_window_round_trips_through_config() {
    use toml::Value;
    let src = "[agent]\nname = \"z\"\n";
    let result = migrate_policy_provider_and_utility_window(src).expect("migrate");
    // Strip comment lines, keep only non-comment TOML lines, and verify it parses.
    let toml_only: String = result
        .output
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    toml::from_str::<Value>(&toml_only).expect("stripped output must be valid TOML");
}

// ── Step 60 — migrate_shell_checkpoints_config (#4990) ───────────────────

#[test]
fn step_60_adds_checkpoints_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_shell_checkpoints_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"tools.shell".to_owned()),
        "sections_changed must include 'tools.shell'"
    );
    assert!(
        result.output.contains("checkpoints_enabled"),
        "output must contain checkpoints_enabled"
    );
    assert!(
        result.output.contains("max_checkpoints"),
        "output must contain max_checkpoints"
    );
}

#[test]
fn step_60_noop_when_checkpoints_enabled_present() {
    let src = "[tools.shell]\ncheckpoints_enabled = true\n";
    let result = migrate_shell_checkpoints_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_60_noop_when_max_checkpoints_present() {
    let src = "[tools.shell]\nmax_checkpoints = 50\n";
    let result = migrate_shell_checkpoints_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_60_idempotent_on_own_output() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_shell_checkpoints_config(src).expect("migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_shell_checkpoints_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must be unchanged on second run"
    );
}

// ── Step 63 — migrate_memory_graph_recall_include_imported (#5015) ────────

#[test]
fn step_63_adds_recall_include_imported_when_absent() {
    let src = "[memory.graph]\nenabled = true\n";
    let result = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .sections_changed
            .contains(&"memory.graph.recall_include_imported".to_owned()),
        "sections_changed must include memory.graph.recall_include_imported"
    );
    assert!(
        result.output.contains("recall_include_imported"),
        "output must contain recall_include_imported"
    );
}

#[test]
fn step_63_noop_when_no_memory_graph_section() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_63_noop_when_key_already_in_memory_graph() {
    let src = "[memory.graph]\nenabled = true\nrecall_include_imported = false\n";
    let result = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_63_noop_when_key_commented_in_memory_graph() {
    let src = "[memory.graph]\nenabled = true\n# recall_include_imported = true\n";
    let result = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

/// Regression for #5109: step 61 adds a `recall_include_imported` comment inside [knowledge].
/// Step 63 must NOT treat that as an idempotency hit — it must still inject into [memory.graph].
#[test]
fn step_63_not_fooled_by_recall_include_imported_in_knowledge_block() {
    // Simulates a config that has been processed by step 61, which adds a [knowledge]
    // advisory containing "recall_include_imported" as a comment line.
    let src = "[memory.graph]\nenabled = true\n\n# [knowledge]\n# recall_include_imported = true\n";
    let result = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(
        result.changed_count, 1,
        "must inject into [memory.graph] even when recall_include_imported appears in [knowledge]"
    );
    assert!(
        result.output.contains("recall_include_imported"),
        "output must contain the injected key"
    );
}

#[test]
fn step_63_idempotent_on_own_output() {
    let src = "[memory.graph]\nenabled = true\n";
    let first = migrate_memory_graph_recall_include_imported(src).expect("migrate");
    assert_eq!(first.changed_count, 1);
    let second =
        migrate_memory_graph_recall_include_imported(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must be unchanged on second run"
    );
}

// ── Step 65 — migrate_tui_theme_config (#5087) ────────────────────────────

#[test]
fn step_65_adds_tui_theme_block_when_absent() {
    let src = "[tui]\ntool_density = \"compact\"\n";
    let result = migrate_tui_theme_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"tui.theme".to_owned()),
        "sections_changed must include tui.theme"
    );
    assert!(
        result.output.contains("tui.theme"),
        "output must reference tui.theme"
    );
}

#[test]
fn step_65_noop_when_tui_theme_section_present() {
    let src = "[tui]\ntool_density = \"compact\"\n\n[tui.theme]\nname = \"zephyr\"\n";
    let result = migrate_tui_theme_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_65_idempotent_on_own_output() {
    let src = "[tui]\ntool_density = \"compact\"\n";
    let first = migrate_tui_theme_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_tui_theme_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 66 — migrate_tui_theme_defaults (#5091) ──────────────────────────

#[test]
fn step_66_inserts_defaults_when_section_present_but_keys_absent() {
    let src = "[tui]\ntool_density = \"compact\"\n\n[tui.theme]\n";
    let result = migrate_tui_theme_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"tui.theme".to_owned()),
        "sections_changed must include tui.theme"
    );
    assert!(
        result.output.contains("name"),
        "output must contain name key"
    );
    assert!(
        result.output.contains("color_mode"),
        "output must contain color_mode key"
    );
    assert!(
        result.output.contains("zephyr"),
        "name default must be zephyr"
    );
    assert!(
        result.output.contains("auto"),
        "color_mode default must be auto"
    );
}

#[test]
fn step_66_noop_when_section_absent() {
    let src = "[tui]\ntool_density = \"compact\"\n";
    let result = migrate_tui_theme_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_66_noop_when_both_keys_present() {
    let src = "[tui]\ntool_density = \"compact\"\n\n[tui.theme]\nname = \"gruvbox-dark\"\ncolor_mode = \"truecolor\"\n";
    let result = migrate_tui_theme_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_66_idempotent_on_own_output() {
    let src = "[tui]\ntool_density = \"compact\"\n\n[tui.theme]\n";
    let first = migrate_tui_theme_defaults(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_tui_theme_defaults(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

#[test]
fn step_66_inserts_only_missing_key_when_one_present() {
    let src = "[tui.theme]\nname = \"classic\"\n";
    let result = migrate_tui_theme_defaults(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("color_mode"),
        "color_mode must be inserted"
    );
    // name must not be duplicated
    assert_eq!(
        result.output.matches("name").count(),
        1,
        "name must appear exactly once"
    );
}

// ── Step 67 — migrate_tui_delights (#5104) ────────────────────────────────

#[test]
fn step_67_injects_delights_block_when_tui_present_and_no_delights() {
    let src = "[tui]\nmotion = \"full\"\n";
    let result = migrate_tui_delights(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("[tui.delights]"),
        "advisory block must be injected"
    );
    assert!(
        result.output.contains("stream_metrics"),
        "stream_metrics key must be in advisory"
    );
    assert_eq!(result.sections_changed, vec!["tui.delights"]);
}

#[test]
fn step_67_noop_when_tui_delights_already_present() {
    let src = "[tui]\nmotion = \"full\"\n\n[tui.delights]\nstream_metrics = false\n";
    let result = migrate_tui_delights(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_67_noop_when_no_tui_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_tui_delights(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_67_idempotent_on_commented_delights() {
    // Simulate a config where the advisory was already injected (commented-out header present).
    let src = "[tui]\nmotion = \"full\"\n\n# [tui.delights]\n# stream_metrics = true\n";
    let result = migrate_tui_delights(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "must not inject twice when commented-out delights already present"
    );
}

// ── Step 68 — migrate_tui_mouse (#5103) ───────────────────────────────────

#[test]
fn step_68_injects_mouse_comment_when_tui_present_and_no_mouse() {
    let src = "[tui]\nmotion = \"full\"\n";
    let result = migrate_tui_mouse(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("mouse"),
        "advisory mouse comment must be injected"
    );
    assert_eq!(result.sections_changed, vec!["tui"]);
}

#[test]
fn step_68_noop_when_no_tui_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_tui_mouse(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_68_noop_when_mouse_already_present() {
    let src = "[tui]\nmouse = false\n";
    let result = migrate_tui_mouse(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_68_idempotent_on_own_output() {
    let src = "[tui]\nmotion = \"full\"\n";
    let first = migrate_tui_mouse(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_tui_mouse(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 69 — migrate_orchestration_asset_sensitivity (spec-068, #3934) ──

#[test]
fn step_69_injects_asset_sensitivity_when_orchestration_present() {
    let src = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_asset_sensitivity(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.output.contains("default_asset_sensitivity"),
        "advisory comment must be injected"
    );
    assert_eq!(
        result.sections_changed,
        vec!["orchestration.default_asset_sensitivity"]
    );
}

#[test]
fn step_69_noop_when_no_orchestration_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_orchestration_asset_sensitivity(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_69_noop_when_key_already_present() {
    let src = "[orchestration]\ndefault_asset_sensitivity = \"public\"\n";
    let result = migrate_orchestration_asset_sensitivity(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_69_idempotent_on_own_output() {
    let src = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_asset_sensitivity(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_orchestration_asset_sensitivity(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 70 — migrate_session_persistence_config (spec-068-session-persistence, #5343) ──

#[test]
fn step_70_injects_session_persistence_keys_when_session_present() {
    let src = "[session]\nprovider_persistence = true\n";
    let result = migrate_session_persistence_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("max_event_log_mb"));
    assert!(result.output.contains("[session.condense]"));
    assert_eq!(
        result.sections_changed,
        vec!["session".to_owned(), "session.condense".to_owned()]
    );
}

#[test]
fn step_70_noop_when_no_session_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_session_persistence_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_70_noop_when_key_already_present() {
    let src = "[session]\nmax_event_log_mb = 256\n";
    let result = migrate_session_persistence_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_70_idempotent_on_own_output() {
    let src = "[session]\nprovider_persistence = true\n";
    let first = migrate_session_persistence_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_session_persistence_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 71 — migrate_serve_config (spec-068 §9, #5343) ──

#[test]
fn step_71_adds_serve_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_serve_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [serve]"));
    assert!(result.output.contains("http_addr"));
    assert_eq!(result.sections_changed, vec!["serve".to_owned()]);
}

#[test]
fn step_71_noop_when_serve_section_already_active() {
    let src = "[serve]\nhttp_addr = \"127.0.0.1:8420\"\n";
    let result = migrate_serve_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_71_noop_when_serve_comment_already_present() {
    let src = "# [serve]\n# http_addr = \"127.0.0.1:8420\"\n";
    let result = migrate_serve_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_71_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_serve_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_serve_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_nli_config tests (step 72, #5438) ────────────────────────────

#[test]
fn step_72_adds_nli_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_nli_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [security.content_isolation.nli]"));
    assert!(result.output.contains("# enabled = false"));
    assert_eq!(
        result.sections_changed,
        vec!["security.content_isolation.nli".to_owned()]
    );
}

#[test]
fn step_72_noop_when_nli_section_already_active() {
    let src = "[security.content_isolation.nli]\nenabled = true\n";
    let result = migrate_nli_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_72_noop_when_nli_comment_already_present() {
    let src = "# [security.content_isolation.nli]\n# enabled = false\n";
    let result = migrate_nli_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_72_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_nli_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_nli_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_secret_masking_config tests (step 73, #5437) ─────────────────

#[test]
fn step_73_adds_secret_masking_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_secret_masking_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .output
            .contains("# [security.content_isolation.secret_masking]")
    );
    assert!(result.output.contains("# enabled = true"));
    assert_eq!(
        result.sections_changed,
        vec!["security.content_isolation.secret_masking".to_owned()]
    );
}

#[test]
fn step_73_noop_when_secret_masking_section_already_active() {
    let src = "[security.content_isolation.secret_masking]\nenabled = true\n";
    let result = migrate_secret_masking_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_73_noop_when_secret_masking_comment_already_present() {
    let src = "# [security.content_isolation.secret_masking]\n# enabled = false\n";
    let result = migrate_secret_masking_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_73_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_secret_masking_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_secret_masking_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_pii_filter_names tests (step 74, #5530) ──────────────────────

#[test]
fn step_74_adds_commented_advisory_when_pii_filter_active_and_missing_field() {
    let src = "[security.pii_filter]\nenabled = true\nfilter_email = true\n";
    let result = migrate_pii_filter_names(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    // Advisory only — must NOT force-activate the noisy heuristic for existing installs (S1).
    assert!(result.output.contains("# filter_names = false"));
    assert!(!result.output.contains("\nfilter_names ="));
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("filter_email = true"));
    assert_eq!(
        result.sections_changed,
        vec!["security.pii_filter".to_owned()]
    );
}

#[test]
fn step_74_noop_when_filter_names_already_present() {
    let src = "[security.pii_filter]\nenabled = true\nfilter_names = false\n";
    let result = migrate_pii_filter_names(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_74_noop_when_filter_names_comment_already_present() {
    let src = "[security.pii_filter]\nenabled = true\n# filter_names = false\n";
    let result = migrate_pii_filter_names(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_74_noop_when_pii_filter_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_pii_filter_names(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_74_idempotent_on_own_output() {
    let src = "[security.pii_filter]\nenabled = true\n";
    let first = migrate_pii_filter_names(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_pii_filter_names(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_llm_stream_limits idempotency regression (#4750, #5945) ──
//
// The guard previously used `section_header_present`, which by design returns `false` for a
// *commented* header — so the step never recognized its own prior output and re-appended the
// block on every subsequent run.

#[test]
fn stream_limits_injects_commented_block_when_llm_section_present() {
    let src = "[llm]\nprovider = \"ollama\"\n";
    let result = migrate_llm_stream_limits(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [llm.stream_limits]"));
    assert_eq!(result.sections_changed, vec!["llm.stream_limits"]);
}

#[test]
fn stream_limits_noop_when_llm_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_llm_stream_limits(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn stream_limits_idempotent_on_own_output() {
    let src = "[llm]\nprovider = \"ollama\"\n";
    let first = migrate_llm_stream_limits(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_llm_stream_limits(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
    let third = migrate_llm_stream_limits(&second.output).expect("third migrate");
    assert_eq!(third.changed_count, 0, "third run must also be a no-op");
    assert_eq!(
        third.output.matches("[llm.stream_limits]").count(),
        1,
        "block must not accumulate across repeated runs"
    );
}

// ── migrate_memory_hebbian_consolidation_config idempotency regression (HL-F3/F4, #3345, #5945) ──
//
// The guard checked `l.trim().starts_with("consolidation_interval_secs")`, but the step's own
// prior output is commented (`# consolidation_interval_secs = ...`), so the check never matched
// and the block re-accumulated on every subsequent run.

#[test]
fn hebbian_consolidation_injects_fields_when_section_present() {
    let src = "[memory.hebbian]\nenabled = true\n";
    let result = migrate_memory_hebbian_consolidation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("HL-F3/F4 consolidation fields"));
}

#[test]
fn hebbian_consolidation_noop_when_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_memory_hebbian_consolidation_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn hebbian_consolidation_idempotent_on_own_output() {
    let src = "[memory.hebbian]\nenabled = true\n";
    let first = migrate_memory_hebbian_consolidation_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second =
        migrate_memory_hebbian_consolidation_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    let third = migrate_memory_hebbian_consolidation_config(&second.output).expect("third migrate");
    assert_eq!(third.changed_count, 0, "third run must also be a no-op");
    assert_eq!(
        third
            .output
            .matches("HL-F3/F4 consolidation fields")
            .count(),
        1,
        "block must not accumulate across repeated runs"
    );
}

// ── migrate_memory_hebbian_spread_config idempotency regression (HL-F5, #3346, #5945) ──
//
// Same defect shape as the consolidation step above: the guard checked
// `l.trim().starts_with("spreading_activation")`, which never matches the step's own commented
// output.

#[test]
fn hebbian_spread_injects_fields_when_section_present() {
    let src = "[memory.hebbian]\nenabled = true\n";
    let result = migrate_memory_hebbian_spread_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("HL-F5 spreading-activation fields"));
}

#[test]
fn hebbian_spread_noop_when_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_memory_hebbian_spread_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn hebbian_spread_idempotent_on_own_output() {
    let src = "[memory.hebbian]\nenabled = true\n";
    let first = migrate_memory_hebbian_spread_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_memory_hebbian_spread_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    let third = migrate_memory_hebbian_spread_config(&second.output).expect("third migrate");
    assert_eq!(third.changed_count, 0, "third run must also be a no-op");
    assert_eq!(
        third
            .output
            .matches("HL-F5 spreading-activation fields")
            .count(),
        1,
        "block must not accumulate across repeated runs"
    );
}

// ── migrate_orchestration_persistence idempotency regression (#3107, #5945) ──
//
// The step used `toml_src.replacen("[orchestration]\n", ..., 1)`, an exact-substring match that
// silently no-ops when the header line is followed by anything other than a bare newline, while
// `changed_count` was unconditionally reported as 1 regardless of whether the replacement
// actually happened.

#[test]
fn orchestration_persistence_injects_key_when_section_present() {
    let src = "[orchestration]\nenabled = true\n";
    let result = migrate_orchestration_persistence(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("persistence_enabled"));
    assert_eq!(
        result.sections_changed,
        vec!["orchestration.persistence_enabled"]
    );
}

#[test]
fn orchestration_persistence_noop_when_no_orchestration_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_orchestration_persistence(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn orchestration_persistence_noop_when_key_already_present() {
    let src = "[orchestration]\npersistence_enabled = true\n";
    let result = migrate_orchestration_persistence(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn orchestration_persistence_idempotent_on_own_output() {
    let src = "[orchestration]\nenabled = true\n";
    let first = migrate_orchestration_persistence(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_orchestration_persistence(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

#[test]
fn orchestration_persistence_detects_and_skips_header_without_trailing_newline() {
    // Simulates the header being immediately followed by other inserted content instead of a
    // bare newline (e.g. another step's inline comment glued onto the header line). The old
    // exact-match `replacen` would silently no-op here while still reporting `changed_count: 1`.
    let src = "[orchestration]# some other advisory comment\nenabled = true\n";
    let result = migrate_orchestration_persistence(src).expect("migrate");
    assert_ne!(
        result.output, src,
        "output must actually change when changed_count is reported as 1"
    );
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("persistence_enabled"));

    // Running again over the actually-mutated output must be a true no-op.
    let second = migrate_orchestration_persistence(&result.output).expect("second migrate");
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, result.output);
}

// ── migrate_orchestration_asset_sensitivity idempotency regression (spec-068, #3934, #5945) ──
//
// Same defect shape as `migrate_orchestration_persistence` above.

#[test]
fn orchestration_asset_sensitivity_detects_and_skips_header_without_trailing_newline() {
    let src = "[orchestration]# some other advisory comment\nenabled = true\n";
    let result = migrate_orchestration_asset_sensitivity(src).expect("migrate");
    assert_ne!(
        result.output, src,
        "output must actually change when changed_count is reported as 1"
    );
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("default_asset_sensitivity"));

    // Running again over the actually-mutated output must be a true no-op.
    let second = migrate_orchestration_asset_sensitivity(&result.output).expect("second migrate");
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, result.output);
}

// ── migrate_memory_hebbian_config idempotency regression (HL-F1/F2, #3344, #5945) ──
//
// The no-op guard required an exact `l.trim() == "[memory.hebbian]"` line match, but the header
// in the shipped `config/default.toml` carries a trailing inline comment
// (`[memory.hebbian]  # HL-F1/F2 (#3344) ...`), so the guard never recognized it as present and
// appended a duplicate commented block on the first run. This also gated
// `migrate_memory_hebbian_consolidation_config` / `migrate_memory_hebbian_spread_config`, whose
// own `has_section` precondition used the identical exact-line match — both never engaged
// against the real shipped config.

#[test]
fn hebbian_base_injects_block_when_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_memory_hebbian_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("[memory.hebbian]"));
    assert_eq!(result.sections_changed, vec!["memory.hebbian"]);
}

#[test]
fn hebbian_base_noop_when_active_header_has_trailing_inline_comment() {
    // Mirrors the real config/default.toml header shape.
    let src = "[memory.hebbian]                       # HL-F1/F2 (#3344) Hebbian edge reinforcement\nenabled = true\n";
    let result = migrate_memory_hebbian_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn hebbian_base_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_memory_hebbian_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_memory_hebbian_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    let third = migrate_memory_hebbian_config(&second.output).expect("third migrate");
    assert_eq!(third.changed_count, 0, "third run must also be a no-op");
    assert_eq!(
        third.output.matches("HL-F1/F2").count(),
        1,
        "block must not accumulate across repeated runs"
    );
}

#[test]
fn hebbian_consolidation_and_spread_engage_against_real_default_toml_header_shape() {
    // Regression for the precondition bug: both steps used to require an exact
    // `l.trim() == "[memory.hebbian]"` match, which fails against a header carrying a trailing
    // inline comment — the shape actually shipped in config/default.toml.
    let src = "[memory.hebbian]                       # HL-F1/F2 (#3344) Hebbian edge reinforcement\nenabled = true\n";
    let consolidation = migrate_memory_hebbian_consolidation_config(src).expect("migrate");
    assert_eq!(
        consolidation.changed_count, 1,
        "consolidation step must engage when the header carries a trailing inline comment"
    );
    let spread = migrate_memory_hebbian_spread_config(src).expect("migrate");
    assert_eq!(
        spread.changed_count, 1,
        "spread step must engage when the header carries a trailing inline comment"
    );
}

// ── migrate_magic_docs_config idempotency regression (#2702, #5945) ──
//
// The guard checked `doc.contains_key("magic_docs")` on the re-parsed document, but the step
// only ever writes a *commented* `# [magic_docs]` block, which is never a parsed table key — so
// the guard was always false on the next run and the block duplicated on every subsequent run.

#[test]
fn magic_docs_injects_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_magic_docs_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [magic_docs]"));
    assert_eq!(result.sections_changed, vec!["magic_docs"]);
}

#[test]
fn magic_docs_noop_when_active_key_present() {
    let src = "[magic_docs]\nenabled = true\n";
    let result = migrate_magic_docs_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn magic_docs_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_magic_docs_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_magic_docs_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    let third = migrate_magic_docs_config(&second.output).expect("third migrate");
    assert_eq!(third.changed_count, 0, "third run must also be a no-op");
    assert_eq!(
        third.output.matches("# [magic_docs]").count(),
        1,
        "block must not accumulate across repeated runs"
    );
}

// ── migrate_durable_shared_db tests (step 79, #5996) ─────────────────────

#[test]
fn step_79_adds_commented_advisory_when_durable_active_and_missing_field() {
    let src = "[durable]\nenabled = true\nencrypt_payload = true\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# shared_db = false"));
    assert!(!result.output.contains("\nshared_db ="));
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("encrypt_payload = true"));
    assert_eq!(
        result.sections_changed,
        vec!["durable.shared_db".to_owned()]
    );
}

#[test]
fn step_79_noop_when_shared_db_already_present() {
    let src = "[durable]\nenabled = true\nshared_db = true\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_79_noop_when_shared_db_comment_already_present() {
    let src = "[durable]\nenabled = true\n# shared_db = false\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_79_noop_when_durable_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_79_noop_when_durable_only_commented_advisory() {
    let src = "# [durable]\n# enabled = false\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_79_does_not_match_durable_retention_subtable() {
    let src = "[durable.retention]\nttl_completed_secs = 604800\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "[durable.retention] alone must not count as an active [durable] table"
    );
}

#[test]
fn step_79_idempotent_on_own_output() {
    let src = "[durable]\nenabled = true\n";
    let first = migrate_durable_shared_db(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_durable_shared_db(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

#[test]
fn step_79_still_adds_advisory_when_unsafe_topology_detected() {
    // encrypt_payload = false + shared_db unset (#6042) triggers a warning as a side effect but
    // must not change the pre-existing advisory-comment behavior or fail the migration.
    let src = "[durable]\nenabled = true\nencrypt_payload = false\n";
    let result = migrate_durable_shared_db(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# shared_db = false"));
    assert_eq!(
        result.sections_changed,
        vec!["durable.shared_db".to_owned()]
    );
}

// ── migrate_durable_hwm_advisory tests (step 95, #6360) ──────────────────

#[test]
fn step_95_adds_advisory_when_durable_active_and_missing_marker() {
    let src = "[durable]\nenabled = true\nencrypt_payload = true\n";
    let result = migrate_durable_hwm_advisory(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("high-water-mark tamper-evidence"));
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("encrypt_payload = true"));
    assert_eq!(
        result.sections_changed,
        vec!["durable.integrity".to_owned()]
    );
}

#[test]
fn step_95_noop_when_marker_already_present() {
    let src = "[durable]\n# high-water-mark tamper-evidence note\nenabled = true\n";
    let result = migrate_durable_hwm_advisory(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_95_noop_when_durable_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_durable_hwm_advisory(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_95_noop_when_durable_only_commented_advisory() {
    let src = "# [durable]\n# enabled = false\n";
    let result = migrate_durable_hwm_advisory(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_95_does_not_match_durable_retention_subtable() {
    let src = "[durable.retention]\nttl_completed_secs = 604800\n";
    let result = migrate_durable_hwm_advisory(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "[durable.retention] alone must not count as an active [durable] table"
    );
}

#[test]
fn step_95_idempotent_on_own_output() {
    let src = "[durable]\nenabled = true\n";
    let first = migrate_durable_hwm_advisory(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_durable_hwm_advisory(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_durable_stale_running_after_secs tests (step 87, #6254) ──────

#[test]
fn step_87_adds_commented_advisory_when_retention_active_and_missing_field() {
    let src = "[durable.retention]\nttl_completed_secs = 604800\n";
    let result = migrate_durable_stale_running_after_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# stale_running_after_secs = 3600"));
    assert!(!result.output.contains("\nstale_running_after_secs ="));
    assert!(result.output.contains("ttl_completed_secs = 604800"));
    assert_eq!(
        result.sections_changed,
        vec!["durable.retention.stale_running_after_secs".to_owned()]
    );
}

#[test]
fn step_87_noop_when_field_already_present() {
    let src = "[durable.retention]\nstale_running_after_secs = 7200\n";
    let result = migrate_durable_stale_running_after_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_87_noop_when_field_comment_already_present() {
    let src = "[durable.retention]\n# stale_running_after_secs = 3600\n";
    let result = migrate_durable_stale_running_after_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_87_noop_when_durable_retention_section_absent() {
    let src = "[durable]\nenabled = true\n";
    let result = migrate_durable_stale_running_after_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_87_noop_when_durable_retention_only_commented_advisory() {
    let src = "# [durable.retention]\n# ttl_completed_secs = 604800\n";
    let result = migrate_durable_stale_running_after_secs(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_87_idempotent_on_own_output() {
    let src = "[durable.retention]\nttl_completed_secs = 604800\n";
    let first = migrate_durable_stale_running_after_secs(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_durable_stale_running_after_secs(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_durable_key_rotation tests (step 97, #6447) ──────────────────

#[test]
fn step_97_adds_active_key_id_when_durable_active_and_missing_field() {
    let src = "[durable]\nenabled = true\nencrypt_payload = true\n";
    let result = migrate_durable_key_rotation(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("\nkey_id = 0\n"));
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("encrypt_payload = true"));
    assert_eq!(result.sections_changed, vec!["durable.key_id".to_owned()]);
}

#[test]
fn step_97_noop_when_key_id_already_present() {
    let src = "[durable]\nenabled = true\nkey_id = 1\n";
    let result = migrate_durable_key_rotation(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_97_noop_when_durable_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_durable_key_rotation(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_97_noop_when_durable_only_commented_advisory() {
    let src = "# [durable]\n# enabled = false\n";
    let result = migrate_durable_key_rotation(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_97_never_adds_previous_key_id() {
    let src = "[durable]\nenabled = true\n";
    let result = migrate_durable_key_rotation(src).expect("migrate");
    assert!(
        !result.output.contains("previous_key_id"),
        "absence of previous_key_id (= no rotation window open) must never be injected"
    );
}

#[test]
fn step_97_idempotent_on_own_output() {
    let src = "[durable]\nenabled = true\n";
    let first = migrate_durable_key_rotation(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_durable_key_rotation(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── is_unsafe_shared_topology tests (#6042) ───────────────────────────────

#[test]
fn unsafe_topology_true_when_encrypt_disabled_and_shared_db_absent() {
    let doc: DocumentMut = "[durable]\nencrypt_payload = false\n".parse().unwrap();
    assert!(is_unsafe_shared_topology(&doc));
}

#[test]
fn unsafe_topology_true_when_shared_db_only_commented() {
    // A commented-out line doesn't set the value — still effectively unset.
    let doc: DocumentMut = "[durable]\nencrypt_payload = false\n# shared_db = false\n"
        .parse()
        .unwrap();
    assert!(is_unsafe_shared_topology(&doc));
}

#[test]
fn unsafe_topology_false_when_shared_db_declared() {
    let doc: DocumentMut = "[durable]\nencrypt_payload = false\nshared_db = true\n"
        .parse()
        .unwrap();
    assert!(!is_unsafe_shared_topology(&doc));
}

#[test]
fn unsafe_topology_false_when_encrypt_payload_true() {
    let doc: DocumentMut = "[durable]\nencrypt_payload = true\n".parse().unwrap();
    assert!(!is_unsafe_shared_topology(&doc));
}

#[test]
fn unsafe_topology_false_when_encrypt_payload_absent() {
    // Absent encrypt_payload defaults to `true` at the config layer, not the dangerous `false`.
    let doc: DocumentMut = "[durable]\nenabled = true\n".parse().unwrap();
    assert!(!is_unsafe_shared_topology(&doc));
}

#[test]
fn unsafe_topology_false_when_durable_section_absent() {
    let doc: DocumentMut = "[agent]\nname = \"zeph\"\n".parse().unwrap();
    assert!(!is_unsafe_shared_topology(&doc));
}

// ── migrate_skill_trust_require_check tests (step 80, #6087) ─────────────────

#[test]
fn step_80_adds_commented_advisory_when_skills_trust_active_and_missing_field() {
    let src = "[skills.trust]\ndefault_level = \"quarantined\"\nlocal_level = \"trusted\"\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result
            .output
            .contains("# require_integrity_check_on_promote = true")
    );
    assert!(
        !result
            .output
            .contains("\nrequire_integrity_check_on_promote =")
    );
    assert!(result.output.contains("default_level = \"quarantined\""));
    assert!(result.output.contains("local_level = \"trusted\""));
    assert_eq!(
        result.sections_changed,
        vec!["skills.trust.require_integrity_check_on_promote".to_owned()]
    );
}

#[test]
fn step_80_noop_when_require_integrity_check_on_promote_already_present() {
    let src = "[skills.trust]\nrequire_integrity_check_on_promote = false\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_80_noop_when_require_integrity_check_on_promote_comment_already_present() {
    let src = "[skills.trust]\n# require_integrity_check_on_promote = true\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_80_noop_when_skills_trust_section_absent() {
    let src = "[skills]\ndefault_level = \"quarantined\"\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_80_noop_when_skills_trust_only_commented_section() {
    let src = "# [skills.trust]\n# scan_on_load = true\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_80_does_not_match_skills_trust_scanner_subtable() {
    let src = "[skills.trust.scanner]\ncapability_escalation_check = false\n";
    let result = migrate_skill_trust_require_check(src).expect("migrate");
    assert_eq!(
        result.changed_count, 0,
        "[skills.trust.scanner] alone must not count as an active [skills.trust] table"
    );
}

#[test]
fn step_80_idempotent_on_own_output() {
    let src = "[skills.trust]\ndefault_level = \"quarantined\"\n";
    let first = migrate_skill_trust_require_check(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_skill_trust_require_check(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_shadow_sentinel_config tests (step 81, spec 050, #5934) ──────────

#[test]
fn step_81_adds_shadow_sentinel_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_shadow_sentinel_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [security.shadow_sentinel]"));
    assert!(result.output.contains("# enabled = false"));
    assert_eq!(
        result.sections_changed,
        vec!["security.shadow_sentinel".to_owned()]
    );
}

#[test]
fn step_81_noop_when_shadow_sentinel_section_already_active() {
    let src = "[security.shadow_sentinel]\nenabled = true\n";
    let result = migrate_shadow_sentinel_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_81_noop_when_shadow_sentinel_comment_already_present() {
    let src = "# [security.shadow_sentinel]\n# enabled = false\n";
    let result = migrate_shadow_sentinel_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_81_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_shadow_sentinel_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_shadow_sentinel_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_a2a_card_trust_config tests (step 82, #5928) ──────────

#[test]
fn step_82_adds_card_trust_block_when_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_a2a_card_trust_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [a2a_client]"));
    assert!(result.output.contains("# card_trust_policy"));
    assert_eq!(result.sections_changed, vec!["a2a_client".to_owned()]);
}

#[test]
fn step_82_noop_when_card_trust_policy_already_active() {
    let src = "[a2a_client]\ncard_trust_policy = \"prefer\"\n";
    let result = migrate_a2a_card_trust_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_82_noop_when_comment_already_present() {
    let src = "# [a2a_client]\n# card_trust_policy = \"ignore\"\n";
    let result = migrate_a2a_card_trust_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_82_idempotent_on_own_output() {
    let src = "[agent]\nname = \"zeph\"\n";
    let first = migrate_a2a_card_trust_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_a2a_card_trust_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

#[test]
fn step_82_injects_even_when_a2a_client_section_active_without_the_field() {
    // An existing active `[a2a_client]` section that never set `card_trust_policy` must
    // still gain the advisory — only the field's own presence suppresses re-injection.
    let src = "[a2a_client]\nrequire_tls = false\n";
    let result = migrate_a2a_card_trust_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# card_trust_policy"));
}

// ── M1 regression tests: narrower `section_header_present`-based guards (#5933) ─────────
//
// `migrate_egress_config`, `migrate_vigil_config`, and `migrate_tools_compression_config`
// previously used a broad, bracket-less substring guard (e.g.
// `contains("[tools.egress]") || contains("tools.egress")`, effectively just
// `contains("tools.egress")`) that also suppressed re-injection for unrelated matches such as a
// root dotted key (`tools.egress.enabled = ...`) or an inline table
// (`compression = { enabled = true }`). The guards now correctly recognize only real section
// headers (active or commented), so these inputs trigger the commented advisory block — this is
// the intended, narrower behavior (not a bug): the old broad match was the exact copy-paste
// anti-pattern #5933 targets, not a deliberate design choice. These tests pin the new behavior.

#[test]
fn migrate_egress_config_injects_on_dotted_key_form_not_a_real_section_header() {
    // A root dotted key mentioning "tools.egress" is not a `[tools.egress]` header — the old
    // broad `contains("tools.egress")` guard used to suppress this input; the new
    // `section_header_present`-based guard does not.
    let src = "tools.egress.enabled = true\n";
    let result = migrate_egress_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [tools.egress]"));
    assert_eq!(result.sections_changed, vec!["tools.egress".to_owned()]);
}

#[test]
fn migrate_vigil_config_injects_on_dotted_key_form_not_a_real_section_header() {
    let src = "security.vigil.enabled = true\n";
    let result = migrate_vigil_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [security.vigil]"));
    assert_eq!(result.sections_changed, vec!["security.vigil".to_owned()]);
}

#[test]
fn migrate_tools_compression_config_injects_on_inline_table_form_not_a_real_section_header() {
    // An inline table under `[tools]` satisfies the old broad
    // `contains("[tools]\n") && contains("compression")` guard without ever declaring a real
    // `[tools.compression]` header — the new guard correctly treats this as absent.
    let src = "[tools]\ncompression = { enabled = true }\n";
    let result = migrate_tools_compression_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("# [tools.compression]"));
    assert_eq!(
        result.sections_changed,
        vec!["tools.compression".to_owned()]
    );
}

// ── Step 84: drop inert [a2a] require_tls/ssrf_protection keys (#5885) ───────────────────

#[test]
fn step_84_removes_both_inert_keys_from_active_a2a_table() {
    let src =
        "[a2a]\nenabled = true\nrequire_tls = true\nssrf_protection = false\nrate_limit = 60\n";
    let result = migrate_a2a_server_remove_inert_fields(src).expect("migrate");
    assert_eq!(result.changed_count, 2);
    assert_eq!(result.sections_changed, vec!["a2a".to_owned()]);
    assert!(!result.output.contains("require_tls"));
    assert!(!result.output.contains("ssrf_protection"));
    // Unrelated keys in the same table must survive untouched.
    assert!(result.output.contains("enabled = true"));
    assert!(result.output.contains("rate_limit = 60"));
}

#[test]
fn step_84_removes_only_the_key_that_is_present() {
    let src = "[a2a]\nrequire_tls = false\n";
    let result = migrate_a2a_server_remove_inert_fields(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(!result.output.contains("require_tls"));
}

#[test]
fn step_84_noop_when_a2a_section_absent() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_a2a_server_remove_inert_fields(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_84_noop_when_a2a_section_present_without_inert_keys() {
    let src = "[a2a]\nenabled = true\nrate_limit = 60\n";
    let result = migrate_a2a_server_remove_inert_fields(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_84_leaves_a2a_client_section_untouched() {
    // [a2a_client]'s own require_tls/ssrf_protection are a distinct, still-active section —
    // only the [a2a] server table's keys are dropped.
    let src = "[a2a]\nenabled = true\nrequire_tls = true\n\n[a2a_client]\nrequire_tls = false\nssrf_protection = true\n";
    let result = migrate_a2a_server_remove_inert_fields(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("[a2a_client]"));
    assert!(result.output.contains("require_tls = false"));
    assert!(result.output.contains("ssrf_protection = true"));
}

#[test]
fn step_84_is_idempotent() {
    let src = "[a2a]\nenabled = true\nrequire_tls = true\nssrf_protection = true\n";
    let first = migrate_a2a_server_remove_inert_fields(src).expect("first migrate");
    assert_eq!(first.changed_count, 2);
    let second = migrate_a2a_server_remove_inert_fields(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 89 — migrate_mcp_media_config (spec-072, #6241) ─────────────────

#[test]
fn step_89_adds_media_passthrough_to_existing_servers() {
    let src = "[mcp]\n\n[[mcp.servers]]\nid = \"foo\"\ncommand = \"foo\"\n\n[[mcp.servers]]\nid = \"bar\"\ncommand = \"bar\"\n";
    let result = migrate_mcp_media_config(src).expect("migrate");
    assert_eq!(result.changed_count, 3, "2 servers + 1 [mcp.media] block");
    assert_eq!(
        result.output.matches("media_passthrough = false").count(),
        2
    );
    assert!(result.output.contains("# [mcp.media]"));
    assert!(
        result
            .sections_changed
            .contains(&"mcp.servers.media_passthrough".to_owned())
    );
    assert!(result.sections_changed.contains(&"mcp.media".to_owned()));
}

#[test]
fn step_89_skips_servers_that_already_have_the_key() {
    let src = "[mcp]\n\n[[mcp.servers]]\nid = \"foo\"\nmedia_passthrough = true\n";
    let result = migrate_mcp_media_config(src).expect("migrate");
    // Only the [mcp.media] block is added; the existing server entry is untouched.
    assert_eq!(result.changed_count, 1);
    assert!(result.output.contains("media_passthrough = true"));
    assert!(!result.output.contains("media_passthrough = false"));
}

#[test]
fn step_89_noop_when_no_mcp_section() {
    let src = "[agent]\nname = \"zeph\"\n";
    let result = migrate_mcp_media_config(src).expect("migrate");
    assert_eq!(
        result.changed_count, 1,
        "only the [mcp.media] block is added"
    );
    assert!(result.output.contains("# [mcp.media]"));
}

#[test]
fn step_89_noop_when_mcp_media_already_present() {
    let src = "[mcp]\n\n[mcp.media]\nmax_image_bytes = 1048576\n";
    let result = migrate_mcp_media_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_89_noop_when_mcp_media_only_commented() {
    let src = "[mcp]\n# [mcp.media]\n# max_image_bytes = 1048576\n";
    let result = migrate_mcp_media_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_89_is_idempotent() {
    let src = "[mcp]\n\n[[mcp.servers]]\nid = \"foo\"\ncommand = \"foo\"\n";
    let first = migrate_mcp_media_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 2, "1 server + 1 [mcp.media] block");
    let second = migrate_mcp_media_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── migrate_search_config tests (spec 006-1-web-search, #6444, #6445) ────

#[test]
fn migrate_search_config_injects_commented_block_content() {
    let src = "[agent]\nmax_turns = 10\n";
    let result = migrate_search_config(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert_eq!(result.sections_changed, vec!["tools.search".to_owned()]);
    assert!(result.output.starts_with(src), "original content preserved");
    assert!(result.output.contains("# [tools.search]"));
    assert!(result.output.contains("# enabled = false"));
    assert!(result.output.contains("# backend = \"brave\""));
    assert!(
        result
            .output
            .contains("# api_key_vault_key = \"ZEPH_WEB_SEARCH_API_KEY\"")
    );
    assert!(
        result
            .output
            .contains("# endpoint = \"https://api.search.brave.com/res/v1/web/search\"")
    );
    assert!(result.output.contains("# max_results = 10"));
    assert!(result.output.contains("# timeout = 15"));
}

#[test]
fn migrate_search_config_noop_when_real_section_present() {
    let src = "[tools.search]\nenabled = true\nbackend = \"brave\"\n";
    let result = migrate_search_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
    assert_eq!(result.sections_changed, [] as [String; 0]);
}

#[test]
fn migrate_search_config_noop_when_commented_block_already_present() {
    let src = "[agent]\nmax_turns = 10\n\n# [tools.search]\n# enabled = false\n";
    let result = migrate_search_config(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_search_config_is_idempotent() {
    let src = "[agent]\nmax_turns = 10\n";
    let first = migrate_search_config(src).expect("first migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_search_config(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output unchanged on second run"
    );
}

// ── Step 106 — migrate_shell_risk_chain_window_turns (#6603) ──────────────────

#[test]
fn step_106_adds_risk_chain_window_turns_block_when_absent() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_shell_risk_chain_window_turns(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert!(
        result.sections_changed.contains(&"tools.shell".to_owned()),
        "sections_changed must include 'tools.shell'"
    );
    assert!(
        result.output.contains("risk_chain_window_turns"),
        "output must contain risk_chain_window_turns"
    );
}

#[test]
fn step_106_noop_when_risk_chain_window_turns_present() {
    let src = "[tools.shell]\nrisk_chain_window_turns = 5\n";
    let result = migrate_shell_risk_chain_window_turns(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_106_idempotent_on_own_output() {
    let src = "[agent]\nname = \"Zeph\"\n";
    let first = migrate_shell_risk_chain_window_turns(src).expect("migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_shell_risk_chain_window_turns(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0, "second run must be a no-op");
    assert_eq!(
        second.output, first.output,
        "output must be unchanged on second run"
    );
}

#[test]
fn step_110_hints_trigger_on_claude_entry_with_server_compaction() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nserver_compaction = true\nmodel = \"x\"\n\n\
               [[llm.providers]]\ntype = \"openai\"\nserver_compaction = true\n";
    let result = migrate_claude_compaction_trigger(src).expect("migrate");
    assert_eq!(result.changed_count, 1);
    assert_eq!(
        result
            .output
            .matches("server_compaction_trigger_tokens")
            .count(),
        1,
        "only the claude entry is annotated"
    );
    assert!(
        result.output.parse::<toml_edit::DocumentMut>().is_ok(),
        "output must stay valid TOML"
    );
}

#[test]
fn step_110_keeps_an_existing_trailing_comment() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nserver_compaction = true # my own note\n";
    let result = migrate_claude_compaction_trigger(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_110_noop_without_claude_server_compaction() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nmodel = \"x\"\n";
    let result = migrate_claude_compaction_trigger(src).expect("migrate");
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn step_110_idempotent_on_own_output() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nserver_compaction = true\n";
    let first = migrate_claude_compaction_trigger(src).expect("migrate");
    assert_eq!(first.changed_count, 1);
    let second = migrate_claude_compaction_trigger(&first.output).expect("second migrate");
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

// ── Step 111 — migrate_memory_context_layout (spec 088, #6846) ──────────────────────

#[test]
fn migrate_memory_context_layout_writes_only_the_explanation_inside_memory() {
    let base = "[memory]\nhistory_limit = 50\n\n[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_context_layout(base).unwrap();
    assert_eq!(result.changed_count, 1);
    let memory_pos = result.output.find("[memory]").unwrap();
    let marker_pos = result.output.find(CONTEXT_LAYOUT_MARKER).unwrap();
    let agent_pos = result.output.find("[agent]").unwrap();
    assert!(
        memory_pos < marker_pos && marker_pos < agent_pos,
        "{}",
        result.output
    );
    for key in [
        "context_layout",
        "turn_context_budget_ratio",
        "history_trim_watermark",
    ] {
        assert!(
            !result.output.contains(&format!("# {key} =")),
            "{key} line must come from the catch-all"
        );
    }
}

#[test]
fn migrate_memory_context_layout_idempotent() {
    let base = "[memory]\nhistory_limit = 50\n";
    let first = migrate_memory_context_layout(base).unwrap();
    let second = migrate_memory_context_layout(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_memory_context_layout_noop_without_memory_section() {
    let base = "[agent]\nname = \"Zeph\"\n";
    let result = migrate_memory_context_layout(base).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, base);
}

#[test]
fn migrate_memory_context_layout_noop_when_key_present() {
    let base = "[memory]\ncontext_layout = \"append\"\n";
    let result = migrate_memory_context_layout(base).unwrap();
    assert_eq!(result.changed_count, 0);
}

use super::memory::CONTEXT_LAYOUT_MARKER;

/// Run every registered step and the catch-all pass, like `handle_migrate_config`.
fn migrate_through_pipeline(src: &str) -> String {
    let mut current = src.to_owned();
    for migration in MIGRATIONS.iter() {
        current = migration.apply(&current).unwrap().output;
    }
    ConfigMigrator::new().migrate(&current).unwrap().output
}

fn reference_default_line(key: &str) -> String {
    let reference = include_str!("../../config/default.toml");
    let prefix = format!("{key} = ");
    let line = reference
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("{key} missing from default.toml"));
    format!("# {line}")
}

const CONTEXT_LAYOUT_KEYS: [&str; 3] = [
    "context_layout",
    "turn_context_budget_ratio",
    "history_trim_watermark",
];

fn assert_each_context_layout_key_once(output: &str) {
    for key in CONTEXT_LAYOUT_KEYS {
        let expected = reference_default_line(key);
        assert_eq!(
            output.lines().filter(|l| *l == expected).count(),
            1,
            "{key} must appear exactly once:\n{output}"
        );
        assert_eq!(
            output.matches(&format!("{key} =")).count(),
            1,
            "{key}:\n{output}"
        );
    }
}

#[test]
fn context_layout_keys_appear_once_after_the_full_pipeline() {
    let old = "[memory]\nhistory_limit = 50\n\n[memory.graph]\nenabled = false\n\n[agent]\nname = \"Zeph\"\n";
    let first = migrate_through_pipeline(old);
    assert_each_context_layout_key_once(&first);
    let line_pos = |header: &str| {
        first
            .lines()
            .position(|l| l == header)
            .unwrap_or_else(|| panic!("{header} header missing"))
    };
    let memory_pos = line_pos("[memory]");
    let graph_pos = line_pos("[memory.graph]");
    let marker_pos = first
        .lines()
        .position(|l| l.starts_with(CONTEXT_LAYOUT_MARKER))
        .unwrap();
    assert!(memory_pos < marker_pos && marker_pos < graph_pos, "{first}");
}

#[test]
fn context_layout_pipeline_is_idempotent() {
    let old = "[memory]\nhistory_limit = 50\n\n[agent]\nname = \"Zeph\"\n";
    let first = migrate_through_pipeline(old);
    let second = migrate_through_pipeline(&first);
    assert_eq!(first, second);
}

#[test]
fn context_layout_pipeline_keeps_a_single_explanation_for_a_config_migrated_by_the_old_step() {
    let old_step_output = "[memory]\nhistory_limit = 50\n\n[agent]\nname = \"Zeph\"\n\n\
        # Context layout (spec 088, #6846): how per-turn context reaches the model.\n\
        # Add these keys under the [memory] table:\n\
        # context_layout = \"auto\"          # auto | replace | append\n";
    let output = migrate_through_pipeline(old_step_output);
    assert_eq!(output.matches(CONTEXT_LAYOUT_MARKER).count(), 1, "{output}");
}

fn section_text<'a>(output: &'a str, header: &str) -> &'a str {
    let start = output
        .lines()
        .scan(0, |off, l| {
            let at = *off;
            *off += l.len() + 1;
            Some((at, l))
        })
        .find(|(_, l)| *l == header)
        .map_or_else(|| panic!("{header} missing:\n{output}"), |(at, _)| at);
    let rest = &output[start + header.len()..];
    rest.find("\n[").map_or(rest, |end| &rest[..end])
}

#[test]
fn migrate_memory_context_layout_ignores_header_text_inside_a_multiline_string() {
    let src = "[agent]\ninstructions = \"\"\"\nPrefer [memory] recall.\n[x] checklist\n\"\"\"\n\n[memory]\nhistory_limit = 50\n";
    let out = migrate_memory_context_layout(src).unwrap().output;
    assert!(
        out.starts_with(
            "[agent]\ninstructions = \"\"\"\nPrefer [memory] recall.\n[x] checklist\n\"\"\"\n"
        ),
        "{out}"
    );
    assert!(
        section_text(&out, "[memory]").contains(CONTEXT_LAYOUT_MARKER),
        "{out}"
    );
    assert!(out.parse::<toml_edit::DocumentMut>().is_ok());
}

#[test]
fn migrate_memory_context_layout_ignores_header_text_in_a_comment() {
    let src = "# see [memory] below\n[agent]\nname = \"Zeph\"\n\n[memory]\nhistory_limit = 50\n";
    let out = migrate_through_pipeline(src);
    assert!(
        !section_text(&out, "[agent]").contains("context_layout"),
        "{out}"
    );
    assert_each_context_layout_key_once(&out);
    assert!(
        section_text(&out, "[memory]").contains(CONTEXT_LAYOUT_MARKER),
        "{out}"
    );
}

#[test]
fn context_layout_pipeline_is_valid_for_an_implicit_memory_table() {
    let src = "[memory.graph]\nenabled = false\n\n[agent]\nname = \"Zeph\"\n";
    let first = migrate_through_pipeline(src);
    assert!(first.parse::<toml_edit::DocumentMut>().is_ok(), "{first}");
    assert_each_context_layout_key_once(&first);
}

#[test]
fn migrate_memory_context_layout_skips_when_only_the_marker_is_present() {
    let src = format!("[memory]\nhistory_limit = 50\n{CONTEXT_LAYOUT_MARKER}: edited by hand.\n");
    assert!(!src.contains("context_layout"));
    let result = migrate_memory_context_layout(&src).unwrap();
    assert_eq!(result.changed_count, 0);
    assert_eq!(result.output, src);
}

#[test]
fn migrate_memory_context_layout_honours_escaped_quotes_in_a_multiline_string() {
    let agent = "[agent]\ninstructions = \"\"\"\nsay \\\"\"\" then\n[memory]\n\"\"\"\n";
    let src = format!("{agent}\n[memory]\nhistory_limit = 50\n");
    let out = migrate_memory_context_layout(&src).unwrap().output;
    assert!(out.starts_with(agent), "{out}");
    let real_header = out.rfind("\n[memory]\n").unwrap();
    assert!(
        out.find(CONTEXT_LAYOUT_MARKER).unwrap() > real_header,
        "{out}"
    );
}

#[test]
fn context_layout_pipeline_is_idempotent_for_an_indented_memory_header() {
    let src = "  [memory]\n  history_limit = 50\n\n[agent]\nname = \"Zeph\"\n";
    let first = migrate_through_pipeline(src);
    assert_each_context_layout_key_once(&first);
    assert_eq!(first, migrate_through_pipeline(&first));
}

#[test]
fn section_helpers_ignore_single_element_array_rows_that_look_like_headers() {
    for row in ["  [3]", "  [\"x\"]", "  [[1, 2], [3]]"] {
        let src = format!(
            "[memory]\nhistory_limit = 50\nmatrix = [\n{row},\n]\nafter = 1\n\n[agent]\nname = \"Zeph\"\n"
        );
        let body = section_body(&src, "memory");
        assert!(
            body.contains("after = 1"),
            "row {row:?} cut the section short: {body:?}"
        );
        assert!(!body.contains("[agent]"), "{body:?}");
        let out = insert_after_section(&src, "memory", "# note\n");
        assert!(out.contains("after = 1\n\n# note\n[agent]"), "{out}");
        assert!(
            out.find("# note").unwrap() > out.find("after = 1").unwrap(),
            "{out}"
        );
    }
}

#[test]
fn section_helpers_recognise_a_header_with_a_hash_inside_a_quoted_key() {
    let src = "[memory]\nhistory_limit = 50\n\n[a.\"x#1\"]\nk = 1\n";
    let body = section_body(src, "memory");
    assert_eq!(body, "history_limit = 50\n\n");
    let out = insert_after_section(src, "memory", "# note\n");
    assert!(
        out.find("# note").unwrap() < out.find("[a.").unwrap(),
        "{out}"
    );
}

#[test]
fn migrate_skill_state_config_adds_advisory_once() {
    let src = "[skills]\nmax_active_skills = 5\n";
    let first = migrate_skill_state_config(src).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(first.output.contains("# [skills.state]"));
    let second = migrate_skill_state_config(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_skill_state_config_noop_without_skills_or_with_section() {
    let no_skills = "[agent]\nname = \"z\"\n";
    assert_eq!(
        migrate_skill_state_config(no_skills).unwrap().changed_count,
        0
    );
    let active = "[skills]\n\n[skills.state]\nenabled = true\n";
    let r = migrate_skill_state_config(active).unwrap();
    assert_eq!(r.changed_count, 0);
    assert_eq!(r.output, active);
}

#[test]
fn migrate_correction_confidence_calibration_adds_advisory_once() {
    let src = "[skills.learning]\nenabled = true\n\n[memory]\nx = 1\n";
    let first = migrate_correction_confidence_calibration(src).unwrap();
    assert_eq!(first.changed_count, 1);
    let comment = first
        .output
        .find("# correction_confidence_calibration")
        .unwrap();
    assert!(comment < first.output.find("[memory]").unwrap());
    let second = migrate_correction_confidence_calibration(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_correction_confidence_calibration_noop_without_learning_table() {
    let src = "[skills]\nmax_active_skills = 5\n";
    let r = migrate_correction_confidence_calibration(src).unwrap();
    assert_eq!(r.changed_count, 0);
    assert_eq!(r.output, src);
}

#[test]
fn migrate_goals_auto_check_adds_advisory_once() {
    let src = "[goals]\nenabled = true\n\n[memory]\nx = 1\n";
    let first = migrate_goals_auto_check(src).unwrap();
    assert_eq!(first.changed_count, 1);
    let comment = first.output.find("# auto_check = false").unwrap();
    assert!(comment < first.output.find("[memory]").unwrap());
    let second = migrate_goals_auto_check(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_goals_auto_check_noop_without_goals_table() {
    let src = "# [goals]\n# enabled = false\n";
    let r = migrate_goals_auto_check(src).unwrap();
    assert_eq!(r.changed_count, 0);
    assert_eq!(r.output, src);
}

#[test]
fn migrate_correction_confidence_calibration_respects_existing_key_in_section_only() {
    let active =
        "[skills.learning]\ncorrection_confidence_calibration = [[0.0, 0.0], [1.0, 1.0]]\n";
    assert_eq!(
        migrate_correction_confidence_calibration(active)
            .unwrap()
            .changed_count,
        0
    );
    let elsewhere =
        "[skills.learning]\nenabled = true\n\n[other]\ncorrection_confidence_calibration = 1\n";
    assert_eq!(
        migrate_correction_confidence_calibration(elsewhere)
            .unwrap()
            .changed_count,
        1
    );
}

#[test]
fn migrate_goals_auto_check_respects_existing_key_in_section_only() {
    let active = "[goals]\nenabled = true\nauto_check = true\n";
    let r = migrate_goals_auto_check(active).unwrap();
    assert_eq!((r.changed_count, r.output.as_str()), (0, active));
    let elsewhere = "[goals]\nenabled = true\n\n[other]\nauto_check = true\n";
    assert_eq!(
        migrate_goals_auto_check(elsewhere).unwrap().changed_count,
        1
    );
}

#[test]
fn migrate_claude_speed_adds_hint_once_to_claude_entries_only() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nmodel = \"claude-opus-5-5\"\n\n[[llm.providers]]\ntype = \"ollama\"\n";
    let first = migrate_claude_speed(src).unwrap();
    assert_eq!(first.changed_count, 1);
    assert_eq!(first.output.matches("# optional: speed").count(), 1);
    let parsed: toml::Value = toml::from_str(&first.output).unwrap();
    assert_eq!(
        parsed["llm"]["providers"][0]["type"].as_str(),
        Some("claude")
    );
    let second = migrate_claude_speed(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_retired_claude_sonnet_model_rewrites_claude_entries_only() {
    let src = "[[llm.providers]]\ntype = \"claude\"\nmodel = \"claude-sonnet-4-5-20250929\" # keep\n\n[[llm.providers]]\ntype = \"openai\"\nmodel = \"claude-sonnet-4-5-20250929\"\n";
    let first = migrate_retired_claude_sonnet_model(src).unwrap();
    assert_eq!(first.changed_count, 1);
    let parsed: toml::Value = toml::from_str(&first.output).unwrap();
    assert_eq!(
        parsed["llm"]["providers"][0]["model"].as_str(),
        Some("claude-sonnet-5-6")
    );
    assert_eq!(
        parsed["llm"]["providers"][1]["model"].as_str(),
        Some("claude-sonnet-4-5-20250929")
    );
    assert!(first.output.contains("# keep"));
    let second = migrate_retired_claude_sonnet_model(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn reference_default_toml_names_no_retired_claude_sonnet_model() {
    let reference = include_str!("../../config/default.toml");
    assert!(!reference.contains("claude-sonnet-4-5-20250929"));
}

#[test]
fn migrate_retired_claude_sonnet_model_noop_without_providers() {
    let src = "[agent]\nname = \"z\"\n";
    let r = migrate_retired_claude_sonnet_model(src).unwrap();
    assert_eq!(r.changed_count, 0);
    assert_eq!(r.output, src);
}

#[test]
fn migrate_claude_speed_skips_entries_with_speed_and_missing_providers() {
    let set = "[[llm.providers]]\ntype = \"claude\"\nspeed = \"fast\"\n";
    assert_eq!(migrate_claude_speed(set).unwrap().changed_count, 0);
    assert_eq!(
        migrate_claude_speed("[agent]\nname = \"z\"\n")
            .unwrap()
            .changed_count,
        0
    );
}

fn run_full_migration(src: &str) -> String {
    let mut current = src.to_owned();
    for migration in MIGRATIONS.iter() {
        current = migration.apply(&current).expect("migration step").output;
    }
    ConfigMigrator::new()
        .migrate(&current)
        .expect("catch-all migrate")
        .output
}

/// Regression for #7313: a config declaring only subtables must not grow on every run.
#[test]
fn migrate_subtable_only_config_is_stable_across_runs() {
    let src = "[security.guardrail]\nenabled = true\n\n\
               [security.content_isolation.quarantine]\nenabled = false\n";
    let first = run_full_migration(src);
    let second = run_full_migration(&first);
    let third = run_full_migration(&second);
    assert_eq!(first, second, "second run must be a no-op");
    assert_eq!(second, third);
    assert_eq!(first.matches("# redact_secrets = ").count(), 1);
    assert_eq!(first.matches("# spotlight_untrusted = ").count(), 1);
}

/// Regression for #7313: advisory keys must sit under their own section header.
#[test]
fn migrate_subtable_only_config_places_keys_under_their_header() {
    let src = "[security.guardrail]\nenabled = true\n\n\
               [security.content_isolation.quarantine]\nenabled = false\n";
    let out = run_full_migration(src);
    let doc: DocumentMut = out.parse().expect("output must stay valid TOML");
    assert!(doc["security"].is_table());
    assert!(section_body(&out, "security").contains("# redact_secrets = "));
    assert!(section_body(&out, "security").contains("# autonomy_level = "));
    let isolation = section_body(&out, "security.content_isolation");
    assert!(isolation.contains("# max_content_size = "), "{out}");
    assert!(isolation.contains("# spotlight_untrusted = "), "{out}");
}

#[test]
fn migrate_array_of_tables_only_llm_is_stable_and_valid() {
    let src = "[[llm.providers]]\nname = \"a\"\ntype = \"ollama\"\nmodel = \"m\"\n";
    let first = run_full_migration(src);
    first.parse::<DocumentMut>().expect("valid TOML");
    assert_eq!(first, run_full_migration(&first));
}

/// A table defined with dotted keys cannot take a header without redefining it.
#[test]
fn migrate_dotted_key_table_gets_no_header_and_stays_valid() {
    let src = "security.redact_secrets = false\n\n[agent]\nname = \"z\"\n";
    let first = run_full_migration(src);
    first.parse::<DocumentMut>().expect("valid TOML");
    assert!(!section_header_present(&first, "security"), "{first}");
    assert!(!first.contains("# autonomy_level = "), "{first}");
    assert_eq!(first, run_full_migration(&first));
}

#[test]
fn planner_max_tokens_former_default_is_commented_out_once() {
    for (src, expected) in [
        (
            "[orchestration]\nenabled = true\nplanner_max_tokens = 4096 # cap\n\n[llm]\n",
            "[orchestration]\nenabled = true\n# planner_max_tokens = 4096 # cap\n\n[llm]\n",
        ),
        (
            "orchestration.planner_max_tokens = 4_096\n",
            "# orchestration.planner_max_tokens = 4_096\n",
        ),
    ] {
        let first = migrate_planner_max_tokens_default(src).unwrap();
        assert_eq!((first.output.as_str(), first.changed_count), (expected, 1));
        let second = migrate_planner_max_tokens_default(&first.output).unwrap();
        assert_eq!((second.output, second.changed_count), (first.output, 0));
    }
}

#[test]
fn planner_max_tokens_other_values_are_kept() {
    for src in [
        "[orchestration]\nplanner_max_tokens = 8192\n",
        "[orchestration]\nenabled = true\n",
        "[other]\nplanner_max_tokens = 4096\n",
    ] {
        let result = migrate_planner_max_tokens_default(src).unwrap();
        assert_eq!((result.output.as_str(), result.changed_count), (src, 0));
    }
}

// ── spaced and quoted section headers (#7338) ───────────────────────────

#[test]
fn spaced_and_quoted_headers_are_recognised() {
    for header in [
        "[security]",
        "[ security ]",
        "[\"security\"]",
        "['security']  # note",
    ] {
        assert!(section_header_present(header, "security"), "{header}");
        let src = format!("{header}\nredact_secrets = false\n[agent]\nname = \"z\"\n");
        let out = insert_after_section(&src, "security", "# added = 1\n");
        assert_eq!(
            out,
            format!("{header}\nredact_secrets = false\n# added = 1\n[agent]\nname = \"z\"\n")
        );
    }
    assert!(section_header_present(
        "[ memory . \"graph\" ]",
        "memory.graph"
    ));
    assert!(!section_header_present("[[security]]", "security"));
    assert!(!section_header_present("[\"security.x\"]", "security"));
    assert!(section_header_present("[\"a]b\"]", "a]b"));
}

#[test]
fn full_migration_of_spaced_header_adds_no_duplicate_table() {
    for header in ["[ security ]", "[\"security\"]"] {
        let src = format!("{header}\nredact_secrets = false\n\n[agent]\nname = \"z\"\n");
        let first = run_full_migration(&src);
        first.parse::<DocumentMut>().expect("valid TOML");
        let body: Vec<&str> = first
            .lines()
            .skip_while(|line| line.trim() != header)
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .collect();
        assert!(
            body.iter()
                .any(|line| line.starts_with("# autonomy_level = ")),
            "{first}"
        );
        assert_eq!(first, run_full_migration(&first));
    }
}

// ── migrate_trajectory_tool_pairs (#7390) ──────────────────────────────

#[test]
fn trajectory_tool_pairs_advisory_is_added_once_inside_the_section() {
    let src = "[security.trajectory]\nhigh_at = 4.0\n\n[agent]\nname = \"z\"\n";
    let first = migrate_trajectory_tool_pairs(src).unwrap();
    assert_eq!(first.changed_count, 1);
    let marker = first
        .output
        .find("# [[security.trajectory.tool_pairs]]")
        .expect("advisory added");
    assert!(
        marker < first.output.find("[agent]").unwrap(),
        "{}",
        first.output
    );
    let second = migrate_trajectory_tool_pairs(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn trajectory_tool_pairs_advisory_skips_configured_rules() {
    let src = "[[security.trajectory.tool_pairs]]\nfirst = [\"fetch\"]\nthen = [\"write\"]\n";
    let inline = "[security.trajectory]\ntool_pairs = []\n";
    for input in [src, inline] {
        let result = migrate_trajectory_tool_pairs(input).unwrap();
        assert_eq!(result.changed_count, 0, "{input}");
        assert_eq!(result.output, input);
    }
}

// ── migrate_unattended_confirmation ────────────────────────────────────

#[test]
fn unattended_confirmation_advisory_is_added_once_inside_security() {
    let src = "[security]\nredact_secrets = true\n\n[agent]\nname = \"z\"\n";
    let first = migrate_unattended_confirmation(src).unwrap();
    assert_eq!(first.changed_count, 1);
    assert!(
        first
            .output
            .starts_with("[security]\n# unattended_confirmation = \"decline\""),
        "{}",
        first.output
    );
    first.output.parse::<toml_edit::DocumentMut>().unwrap();
    let second = migrate_unattended_confirmation(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn unattended_confirmation_advisory_is_a_commented_block_without_a_security_section() {
    for src in [
        "",
        "[agent]\nname = \"z\"",
        "[security.trajectory]\nhigh_at = 4.0\n",
    ] {
        let first = migrate_unattended_confirmation(src).unwrap();
        assert_eq!(first.changed_count, 1, "{src}");
        assert!(
            first
                .output
                .contains("\n# [security]\n# unattended_confirmation"),
            "{}",
            first.output
        );
        first.output.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            migrate_unattended_confirmation(&first.output)
                .unwrap()
                .changed_count,
            0
        );
    }
}

#[test]
fn unattended_confirmation_advisory_skips_a_present_key() {
    for src in [
        "[security]\nunattended_confirmation = \"approve\"\n",
        "security = { unattended_confirmation = \"decline\" }\n",
        "[security]\n#unattended_confirmation = \"approve\"\n",
    ] {
        let result = migrate_unattended_confirmation(src).unwrap();
        assert_eq!(result.changed_count, 0, "{src}");
        assert_eq!(result.output, src);
    }
}

// ── insertion below spaced, commented, EOF and CRLF headers (#7419) ─────

type Step = fn(&str) -> Result<MigrationResult, MigrateError>;

#[test]
fn header_anchored_steps_insert_once_below_any_header_form() {
    let steps: [(Step, &str, &str); 7] = [
        (
            migrate_sandbox_egress_filter,
            "tools.sandbox",
            "# denied_domains",
        ),
        (
            migrate_fidelity_timeout_defaults,
            "memory.fidelity",
            "# embed_timeout_secs",
        ),
        (
            migrate_mcp_elicitation_config,
            "mcp",
            "# elicitation_enabled",
        ),
        (
            migrate_mcp_max_connect_attempts,
            "mcp",
            "# max_connect_attempts",
        ),
        (
            migrate_mcp_retry_and_tool_timeout,
            "mcp",
            "# tool_timeout_secs",
        ),
        (
            migrate_session_persist_provider_overrides,
            "session",
            "# persist_provider_overrides",
        ),
        (
            migrate_session_persistence_config,
            "session",
            "# max_event_log_mb",
        ),
    ];
    for (step, section, marker) in steps {
        let spaced = format!("[ {section} ]");
        let commented = format!("[{section}] # note");
        let plain = format!("[{section}]");
        for (header, eol, body) in [
            (&commented, "\n", "x = 1\n"),
            (&spaced, "\n", "x = 1\n"),
            (&plain, "", ""),
            (&plain, "\r\n", "x = 1\r\n"),
        ] {
            let src = format!("{header}{eol}{body}");
            let first = step(&src).expect("first migrate");
            assert_eq!(first.changed_count, 1, "{src:?}");
            let line_end = if eol.is_empty() { "\n" } else { eol };
            assert!(
                first.output.starts_with(&format!("{header}{line_end}# ")),
                "{:?}",
                first.output
            );
            assert_eq!(first.output.matches(marker).count(), 1, "{src:?}");
            if eol == "\r\n" {
                let inserted = first.output.split("x = 1").next().unwrap();
                assert_eq!(
                    inserted.matches('\n').count(),
                    inserted.matches("\r\n").count(),
                    "{:?}",
                    first.output
                );
            }
            first.output.parse::<DocumentMut>().expect("valid TOML");
            let second = step(&first.output).expect("second migrate");
            assert_eq!(second.changed_count, 0, "{src:?}");
            assert_eq!(second.output, first.output);
        }
    }
}

// ── migrate_trajectory_inheritance_factor (#7391) ──────────────────────

#[test]
fn migrate_trajectory_inheritance_factor_removes_the_key_once() {
    let src = "[security.trajectory]\n# keep\nhigh_at = 4.0\nsubagent_inheritance_factor = 0.5\n";
    let first = migrate_trajectory_inheritance_factor(src).unwrap();
    assert_eq!(first.changed_count, 1);
    assert_eq!(
        first.output,
        "[security.trajectory]\n# keep\nhigh_at = 4.0\n"
    );
    let second = migrate_trajectory_inheritance_factor(&first.output).unwrap();
    assert_eq!(second.changed_count, 0);
    assert_eq!(second.output, first.output);
}

#[test]
fn migrate_trajectory_inheritance_factor_leaves_other_configs_alone() {
    for src in [
        "",
        "[security]\nredact_secrets = true\n",
        "[security.trajectory]\n# subagent_inheritance_factor = 0.5\nhigh_at = 4.0\n",
    ] {
        let result = migrate_trajectory_inheritance_factor(src).unwrap();
        assert_eq!(result.changed_count, 0, "{src}");
        assert_eq!(result.output, src);
    }
}

/// #7516: through the whole chain the wizard-written opt-out is removed once; a `false` set
/// after that migration survives every later run.
#[test]
fn registry_removes_the_wizard_pii_opt_out_only_once() {
    fn run(src: &str) -> String {
        MIGRATIONS.iter().fold(src.to_owned(), |toml, step| {
            step.apply(&toml).unwrap().output
        })
    }
    fn pii_enabled(src: &str) -> Option<bool> {
        let doc = src.parse::<DocumentMut>().unwrap();
        doc.get("classifiers")?.get("pii_enabled")?.as_bool()
    }

    let wizard = "[classifiers]\nenabled = true\npii_enabled = false\npii_ner_max_chars = 8192\n";
    let migrated = run(wizard);
    assert_eq!(pii_enabled(&migrated), None, "{migrated}");

    let opted_out = migrated.replacen(
        "enabled = true\n",
        "enabled = true\npii_enabled = false\n",
        1,
    );
    assert_eq!(pii_enabled(&run(&opted_out)), Some(false), "{opted_out}");
}
