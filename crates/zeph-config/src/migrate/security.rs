// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Migration of the security controls' provider keys (#7270).
//!
//! `[security.guardrail] provider` and `[security.content_isolation.quarantine] model` used to
//! accept a provider type string and to default to one (`ollama`, `claude`). They now name a
//! `[[llm.providers]]` entry and default to the primary entry, so this step rewrites what an
//! existing config relied on. `[security.content_isolation.nli] provider` and
//! `[security.causal_ipi] provider` could hold a type string too; an unknown name there is rejected
//! at startup (#7301), so it is rewritten to the entry name as well.

use toml_edit::{DocumentMut, Item, Key, TableLike, Value};

use super::{MigrateError, MigrationResult, insert_after_section, insert_below_header};

/// The guardrail timeout the shipped configs used to write out.
const OLD_GUARDRAIL_TIMEOUT_MS: i64 = 500;

/// Location of one security check's provider key.
struct ControlKey {
    table: &'static [&'static str],
    key: &'static str,
    /// Provider type the key resolved to when it was absent; `None` when that was the primary.
    old_default: Option<&'static str>,
}

const GUARDRAIL: ControlKey = ControlKey {
    table: &["security", "guardrail"],
    key: "provider",
    old_default: Some("ollama"),
};

const QUARANTINE: ControlKey = ControlKey {
    table: &["security", "content_isolation", "quarantine"],
    key: "model",
    old_default: Some("claude"),
};

const NLI: ControlKey = ControlKey {
    table: &["security", "content_isolation", "nli"],
    key: "provider",
    old_default: None,
};

const CAUSAL_IPI: ControlKey = ControlKey {
    table: &["security", "causal_ipi"],
    key: "provider",
    old_default: None,
};

pub(super) struct PoolEntry {
    pub(super) name: String,
    pub(super) kind: String,
}

impl PoolEntry {
    fn from_table(entry: &dyn TableLike) -> Option<Self> {
        let kind = entry.get("type")?.as_str()?.to_owned();
        let name = entry
            .get("name")
            .and_then(Item::as_str)
            .map_or_else(|| kind.clone(), str::to_owned);
        Some(Self { name, kind })
    }

    pub(super) fn is_named(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }
}

enum KeyChange {
    Keep,
    Set(String),
    Remove,
}

pub(super) fn pool(doc: &DocumentMut) -> Vec<PoolEntry> {
    let Some(providers) = doc
        .get("llm")
        .and_then(Item::as_table_like)
        .and_then(|llm| llm.get("providers"))
    else {
        return Vec::new();
    };
    if let Some(tables) = providers.as_array_of_tables() {
        return tables
            .iter()
            .filter_map(|table| PoolEntry::from_table(table))
            .collect();
    }
    providers.as_array().map_or_else(Vec::new, |array| {
        array
            .iter()
            .filter_map(Value::as_inline_table)
            .filter_map(|table| PoolEntry::from_table(table))
            .collect()
    })
}

pub(super) fn table_mut<'a>(
    doc: &'a mut DocumentMut,
    path: &[&str],
) -> Option<&'a mut dyn TableLike> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for segment in path {
        table = table.get_mut(segment)?.as_table_like_mut()?;
    }
    Some(table)
}

fn key_change(table: &dyn TableLike, control: &ControlKey, pool: &[PoolEntry]) -> KeyChange {
    let enabled = table.get("enabled").and_then(Item::as_bool) == Some(true);
    match table.get(control.key) {
        Some(item) => match item.as_str() {
            Some(value) if pool.iter().any(|entry| entry.is_named(value)) => KeyChange::Keep,
            Some(value) => match pool.iter().find(|entry| entry.kind == value) {
                Some(entry) => KeyChange::Set(entry.name.clone()),
                None if control.old_default == Some(value) => KeyChange::Remove,
                None => KeyChange::Keep,
            },
            None => KeyChange::Keep,
        },
        // An enabled control ran on the first entry matching the old default by name or type.
        None => control
            .old_default
            .filter(|_| enabled)
            .and_then(|old| {
                pool.iter()
                    .find(|entry| entry.name == old || entry.kind == old)
            })
            .map_or(KeyChange::Keep, |entry| KeyChange::Set(entry.name.clone())),
    }
}

fn apply_key_change(table: &mut dyn TableLike, key: &str, change: KeyChange) -> bool {
    match change {
        KeyChange::Keep => false,
        KeyChange::Remove => table.remove(key).is_some(),
        KeyChange::Set(name) => {
            let mut value = Value::from(name);
            if let Some(old) = table.get(key).and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert(key, Item::Value(value));
            true
        }
    }
}

/// Removes the old shipped `timeout_ms` once the guardrail runs on the primary provider, so the
/// timeout is scaled by that provider's kind instead of blocking every message after 500 ms.
fn drop_old_guardrail_timeout(table: &mut dyn TableLike) -> bool {
    table.get(GUARDRAIL.key).is_none()
        && table.get("timeout_ms").and_then(Item::as_integer) == Some(OLD_GUARDRAIL_TIMEOUT_MS)
        && table.remove("timeout_ms").is_some()
}

/// Rewrite the guardrail, quarantine, NLI and causal IPI provider keys to `[[llm.providers]]`
/// entry names (#7270, #7301).
///
/// For each key, the value is the explicit one, or the old default when the control is enabled
/// and the key is absent (NLI and causal IPI have none). A value naming an entry is kept; the type of an entry is replaced with
/// that entry's name; an unmatched old default is removed, so the primary entry is used; anything
/// else is left for startup validation to report. Afterwards a `guardrail.timeout_ms` of exactly
/// 500 is removed when no guardrail provider remains. Running the step twice changes nothing.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_security_provider_refs;
///
/// let src = "[[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n\
///            [security.guardrail]\nenabled = true\nprovider = \"ollama\"\n";
/// let out = migrate_security_provider_refs(src)?.output;
/// assert!(out.contains("provider = \"local\""));
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_security_provider_refs(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<DocumentMut>()?;
    let pool = pool(&doc);
    let mut changed_count = 0;
    let mut sections_changed = Vec::new();

    for control in [GUARDRAIL, QUARANTINE, NLI, CAUSAL_IPI] {
        let Some(table) = table_mut(&mut doc, control.table) else {
            continue;
        };
        let change = key_change(table, &control, &pool);
        let mut changes = usize::from(apply_key_change(table, control.key, change));
        if control.table == GUARDRAIL.table {
            changes += usize::from(drop_old_guardrail_timeout(table));
        }
        if changes > 0 {
            changed_count += changes;
            sections_changed.push(control.table.join("."));
        }
    }

    let output = if changed_count == 0 {
        toml_src.to_owned()
    } else {
        doc.to_string()
    };
    Ok(MigrationResult {
        output,
        changed_count,
        sections_changed,
    })
}

const TOOL_PAIRS_ADVISORY: &str = "\
# ToolPairTransition: a `then` tool at most `within_turns` turns after a `first` tool (#7390).\n\
# The rule below is the built-in default; your rules replace it, `tool_pairs = []` turns it off.\n\
# [[security.trajectory.tool_pairs]]\n\
# first = [\"web_scrape\", \"fetch\"]\n\
# then = [\"write\", \"edit\"]\n\
# path_prefixes = [\"/etc\", \"/private/etc\", \"/usr\", \"/bin\", \"/sbin\", \"/lib\", \"/lib64\", \"/boot\", \"/System\", \"/Library\"]\n\
# within_turns = 1\n";

/// Adds the built-in `[[security.trajectory.tool_pairs]]` rule, commented out, to configs that do
/// not have the key, so operators learn that the `ToolPairTransition` rules can be changed.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_trajectory_tool_pairs;
///
/// let out = migrate_trajectory_tool_pairs("[security.trajectory]\nhigh_at = 4.0\n")?;
/// assert!(out.output.contains("# [[security.trajectory.tool_pairs]]"));
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_trajectory_tool_pairs(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let doc = toml_src.parse::<DocumentMut>()?;
    let configured = doc
        .get("security")
        .and_then(|security| security.get("trajectory"))
        .and_then(|trajectory| trajectory.get("tool_pairs"))
        .is_some();
    if configured || toml_src.contains("[[security.trajectory.tool_pairs]]") {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }
    Ok(MigrationResult {
        output: insert_after_section(toml_src, "security.trajectory", TOOL_PAIRS_ADVISORY),
        changed_count: 1,
        sections_changed: vec!["security.trajectory.tool_pairs".to_owned()],
    })
}

const UNATTENDED_CONFIRMATION_ADVISORY: &str = "# unattended_confirmation = \"decline\"  # serve and daemon mode: \"decline\" or \"approve\"\n";

/// Adds `[security] unattended_confirmation`, commented out, to configs that do not have the key,
/// so operators learn that serve and daemon mode decline tool confirmations and how to opt in.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_unattended_confirmation;
///
/// let out = migrate_unattended_confirmation("[security]\nredact_secrets = true\n")?;
/// assert!(out.output.starts_with("[security]\n# unattended_confirmation = \"decline\""));
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_unattended_confirmation(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let doc = toml_src.parse::<DocumentMut>()?;
    let configured = doc
        .get("security")
        .and_then(|security| security.get("unattended_confirmation"))
        .is_some();
    let advertised = toml_src.lines().any(|line| {
        line.trim_start()
            .strip_prefix('#')
            .is_some_and(|rest| rest.trim_start().starts_with("unattended_confirmation"))
    });
    if configured || advertised {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }
    let output = insert_below_header(toml_src, "security", UNATTENDED_CONFIRMATION_ADVISORY)
        .unwrap_or_else(|| {
            let gap = if toml_src.is_empty() || toml_src.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            format!("{toml_src}{gap}\n# [security]\n{UNATTENDED_CONFIRMATION_ADVISORY}")
        });
    Ok(MigrationResult {
        output,
        changed_count: 1,
        sections_changed: vec!["security.unattended_confirmation".to_owned()],
    })
}

/// Removes `[security.trajectory] subagent_inheritance_factor`, which never had an effect: a
/// sub-agent runs its tools under the parent's live risk level (#7391).
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_trajectory_inheritance_factor;
///
/// let out = migrate_trajectory_inheritance_factor(
///     "[security.trajectory]\nsubagent_inheritance_factor = 0.5\nhigh_at = 4.0\n",
/// )?;
/// assert_eq!(out.output, "[security.trajectory]\nhigh_at = 4.0\n");
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_trajectory_inheritance_factor(
    toml_src: &str,
) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<DocumentMut>()?;
    let removed = doc
        .get_mut("security")
        .and_then(Item::as_table_like_mut)
        .and_then(|security| security.get_mut("trajectory"))
        .and_then(Item::as_table_like_mut)
        .and_then(|trajectory| trajectory.remove("subagent_inheritance_factor"))
        .is_some();
    if !removed {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }
    Ok(MigrationResult {
        output: doc.to_string(),
        changed_count: 1,
        sections_changed: vec!["security.trajectory".to_owned()],
    })
}

/// Removes the `[classifiers] pii_enabled = false` that the former `--init` wizard wrote by
/// default, so NER PII detection stays on after the upgrade (#7516).
///
/// Only a section that still carries `pii_ner_max_chars`, which every config written by that
/// wizard has, is touched. [`migrate_pii_ner_max_bytes`] renames the key and therefore has to
/// run after this step; later runs keep a `false` the user sets on purpose.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_pii_wizard_opt_out;
///
/// let src = "[classifiers]\npii_enabled = false\npii_ner_max_chars = 8192\n";
/// assert_eq!(
///     migrate_pii_wizard_opt_out(src)?.output,
///     "[classifiers]\npii_ner_max_chars = 8192\n"
/// );
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_pii_wizard_opt_out(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<DocumentMut>()?;
    let removed = doc
        .get_mut("classifiers")
        .and_then(Item::as_table_like_mut)
        .is_some_and(|classifiers| {
            classifiers.contains_key("pii_ner_max_chars")
                && classifiers.get("pii_enabled").and_then(Item::as_bool) == Some(false)
                && classifiers.remove("pii_enabled").is_some()
        });
    if !removed {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }
    Ok(MigrationResult {
        output: doc.to_string(),
        changed_count: 1,
        sections_changed: vec!["classifiers".to_owned()],
    })
}

/// Renames `[classifiers] pii_ner_max_chars` to `pii_ner_max_bytes`, the unit the value was
/// always applied in (#7053). An existing `pii_ner_max_bytes` wins over the old key.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_pii_ner_max_bytes;
///
/// let out = migrate_pii_ner_max_bytes("[classifiers]\npii_ner_max_chars = 1234\n")?;
/// assert_eq!(out.output, "[classifiers]\npii_ner_max_bytes = 1234\n");
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_pii_ner_max_bytes(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<DocumentMut>()?;
    let renamed = doc
        .get_mut("classifiers")
        .and_then(Item::as_table_like_mut)
        .is_some_and(|classifiers| {
            let Some((key, item)) = classifiers.get_key_value("pii_ner_max_chars") else {
                return false;
            };
            let renamed = Key::new("pii_ner_max_bytes").with_leaf_decor(key.leaf_decor().clone());
            let item = item.clone();
            classifiers.remove("pii_ner_max_chars");
            classifiers.entry_format(&renamed).or_insert(item);
            true
        });
    if !renamed {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }
    Ok(MigrationResult {
        output: doc.to_string(),
        changed_count: 1,
        sections_changed: vec!["classifiers".to_owned()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pii_ner_limit_rename_keeps_an_existing_new_key_and_the_key_comment() {
        let both = "[classifiers]\npii_ner_max_chars = 1\npii_ner_max_bytes = 2\n";
        assert_eq!(
            migrate_pii_ner_max_bytes(both).unwrap().output,
            "[classifiers]\npii_ner_max_bytes = 2\n"
        );
        let commented = "[classifiers]\n# NER input cap\npii_ner_max_chars = 1\n";
        assert_eq!(
            migrate_pii_ner_max_bytes(commented).unwrap().output,
            "[classifiers]\n# NER input cap\npii_ner_max_bytes = 1\n"
        );
    }

    #[test]
    fn pii_wizard_opt_out_removal_keeps_the_rest_of_the_section() {
        for (src, expected) in [
            (
                "[classifiers]\n# master switch\nenabled = true\npii_enabled = false\npii_ner_max_chars = 1\n",
                "[classifiers]\n# master switch\nenabled = true\npii_ner_max_chars = 1\n",
            ),
            (
                "classifiers = { pii_enabled = false, pii_ner_max_chars = 1 }\n",
                "classifiers = { pii_ner_max_chars = 1 }\n",
            ),
        ] {
            let result = migrate_pii_wizard_opt_out(src).unwrap();
            assert_eq!(
                (result.output.as_str(), result.changed_count),
                (expected, 1)
            );
            assert_eq!(result.sections_changed, ["classifiers"]);
        }
    }

    #[test]
    fn pii_wizard_opt_out_is_removed_only_next_to_the_old_limit_key() {
        for kept in [
            "[classifiers]\npii_enabled = false\npii_ner_max_bytes = 8192\n",
            "[classifiers]\npii_enabled = false\n",
            "[classifiers]\npii_enabled = true\npii_ner_max_chars = 8192\n",
            "[classifiers]\n# pii_enabled = false\npii_ner_max_chars = 8192\n",
            "[classifiers]\npii_enabled = \"false\"\npii_ner_max_chars = 8192\n",
            "[agent]\nname = \"zeph\"\n",
        ] {
            let result = migrate_pii_wizard_opt_out(kept).unwrap();
            assert_eq!((result.output.as_str(), result.changed_count), (kept, 0));
        }
    }

    const POOL: &str = "[[llm.providers]]\nname = \"main\"\ntype = \"claude\"\n\n\
                        [[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n";

    fn migrate(body: &str) -> MigrationResult {
        migrate_security_provider_refs(&format!("{POOL}{body}")).unwrap()
    }

    /// The old `--init` wizard also wrote a type string as the NLI provider; left alone, NLI would
    /// silently fall back to the primary provider after the upgrade.
    #[test]
    fn nli_type_string_is_rewritten_to_the_entry_name() {
        let result =
            migrate("[security.content_isolation.nli]\nenabled = true\nprovider = \"ollama\"\n");
        assert_eq!(result.changed_count, 1);
        assert!(result.output.contains("provider = \"local\""));
        assert_eq!(result.sections_changed, ["security.content_isolation.nli"]);
    }

    #[test]
    fn nli_without_a_type_string_is_left_alone() {
        for body in [
            "[security.content_isolation.nli]\nenabled = true\n",
            "[security.content_isolation.nli]\nenabled = true\nprovider = \"\"\n",
            "[security.content_isolation.nli]\nenabled = true\nprovider = \"openai\"\n",
        ] {
            assert_eq!(migrate(body).changed_count, 0, "{body}");
        }
    }

    /// The old resolver matched an entry's name as well as its type, so an entry merely named
    /// after the old default is the one an enabled control without a key ran on.
    #[test]
    fn absent_key_matches_an_entry_named_after_the_old_default() {
        let src = "[[llm.providers]]\nname = \"main\"\ntype = \"openai\"\n\n\
                   [[llm.providers]]\nname = \"claude\"\ntype = \"compatible\"\n\n\
                   [security.content_isolation.quarantine]\nenabled = true\n";
        let result = migrate_security_provider_refs(src).unwrap();
        assert_eq!(result.changed_count, 1);
        assert!(result.output.contains("model = \"claude\""));
    }

    #[test]
    fn causal_ipi_type_string_is_rewritten_and_stable() {
        let first = migrate("[security.causal_ipi]\nenabled = true\nprovider = \"ollama\"\n");
        assert_eq!(first.changed_count, 1);
        assert!(first.output.contains("provider = \"local\""));
        let second = migrate_security_provider_refs(&first.output).unwrap();
        assert_eq!(second.changed_count, 0);
        assert_eq!(second.output, first.output);
    }

    #[test]
    fn explicit_entry_name_in_another_case_is_kept() {
        let result = migrate("[security.guardrail]\nenabled = true\nprovider = \"LOCAL\"\n");
        assert_eq!(result.changed_count, 0);
    }

    #[test]
    fn unknown_value_is_left_for_startup_validation() {
        let result = migrate("[security.guardrail]\nenabled = true\nprovider = \"nope\"\n");
        assert_eq!(result.changed_count, 0);
    }

    #[test]
    fn absent_key_of_a_disabled_control_stays_absent() {
        let result = migrate("[security.content_isolation.quarantine]\nenabled = false\n");
        assert_eq!(result.changed_count, 0);
    }

    #[test]
    fn old_timeout_is_removed_when_the_guardrail_moves_to_the_primary() {
        let result = migrate_security_provider_refs(
            "[[llm.providers]]\ntype = \"claude\"\n\n\
             [security.guardrail]\nenabled = true\nprovider = \"ollama\"\ntimeout_ms = 500\n",
        )
        .unwrap();
        assert!(!result.output.contains("provider = \"ollama\""));
        assert!(!result.output.contains("timeout_ms"));
    }

    #[test]
    fn old_timeout_is_removed_from_a_disabled_guardrail_without_a_provider() {
        let result = migrate("[security.guardrail]\nenabled = false\ntimeout_ms = 500\n");
        assert!(!result.output.contains("timeout_ms"));
    }

    #[test]
    fn timeout_is_kept_with_a_provider_or_a_custom_value() {
        for body in [
            "[security.guardrail]\nprovider = \"local\"\ntimeout_ms = 500\n",
            "[security.guardrail]\ntimeout_ms = 750\n",
        ] {
            assert_eq!(migrate(body).changed_count, 0, "{body}");
        }
    }

    #[test]
    fn inline_tables_are_migrated_and_the_result_is_stable() {
        let src = "llm = { providers = [{ name = \"q\", type = \"claude\" }] }\n\
                   security = { content_isolation = { quarantine = { enabled = true } } }\n";
        let first = migrate_security_provider_refs(src).unwrap();
        assert_eq!(first.changed_count, 1);
        assert!(first.output.contains("model = \"q\""), "{}", first.output);
        let second = migrate_security_provider_refs(&first.output).unwrap();
        assert_eq!(second.changed_count, 0);
        assert_eq!(second.output, first.output);
    }
}
