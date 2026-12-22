// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Migration of `[acp] available_models` keys to `{entry name}:{model}` (#7309).
//!
//! The keys used to start with the provider type, which selected the first `[[llm.providers]]`
//! entry of that type. The ACP provider factory now looks the prefix up as an entry name.

use std::collections::HashSet;

use toml_edit::{Array, Item, Value};

use super::security::{PoolEntry, pool, table_mut};
use super::{MigrateError, MigrationResult};

/// The key under the current scheme, or `None` when `key` already is right or cannot be mapped.
fn renamed_key(key: &str, pool: &[PoolEntry]) -> Option<String> {
    let (prefix, model) = key.split_once(':')?;
    if pool.iter().any(|entry| entry.is_named(prefix)) {
        return None;
    }
    let entry = pool.iter().find(|entry| entry.kind == prefix)?;
    Some(format!("{}:{model}", entry.name))
}

/// Rewrites the keys of `models` in place, dropping a rewritten key that is already listed.
fn rename_keys(models: &mut Array, pool: &[PoolEntry]) -> usize {
    let mut listed: HashSet<String> = models
        .iter()
        .filter_map(Value::as_str)
        .filter(|key| renamed_key(key, pool).is_none())
        .map(str::to_owned)
        .collect();
    let mut changed = 0;
    let mut index = 0;
    while index < models.len() {
        let Some(new_key) = models
            .get(index)
            .and_then(Value::as_str)
            .and_then(|key| renamed_key(key, pool))
        else {
            index += 1;
            continue;
        };
        changed += 1;
        if !listed.insert(new_key.clone()) {
            models.remove(index);
            continue;
        }
        if let Some(slot) = models.get_mut(index) {
            let decor = slot.decor().clone();
            *slot = Value::from(new_key);
            *slot.decor_mut() = decor;
        }
        index += 1;
    }
    changed
}

/// Rewrite `[acp] available_models` items from `{provider type}:{model}` to
/// `{entry name}:{model}` (#7309).
///
/// An item whose prefix names no `[[llm.providers]]` entry (ignoring case) but is the type of one
/// gets the name of the first entry of that type, which is the entry it selected before. Other
/// items are kept. Running the step twice changes nothing.
///
/// # Errors
///
/// Returns [`MigrateError`] when `toml_src` is not valid TOML.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::migrate_acp_model_keys;
///
/// let src = "[[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n\
///            [acp]\navailable_models = [\"ollama:qwen3:8b\"]\n";
/// let out = migrate_acp_model_keys(src)?.output;
/// assert!(out.contains("\"local:qwen3:8b\""));
/// # Ok::<(), zeph_config::migrate::MigrateError>(())
/// ```
pub fn migrate_acp_model_keys(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<toml_edit::DocumentMut>()?;
    let pool = pool(&doc);
    let changed_count = table_mut(&mut doc, &["acp"])
        .and_then(|acp| acp.get_mut("available_models"))
        .and_then(Item::as_array_mut)
        .map_or(0, |models| rename_keys(models, &pool));
    let (output, sections_changed) = if changed_count == 0 {
        (toml_src.to_owned(), Vec::new())
    } else {
        (doc.to_string(), vec!["acp".to_owned()])
    };
    Ok(MigrationResult {
        output,
        changed_count,
        sections_changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const POOL: &str = "[[llm.providers]]\nname = \"cloud\"\ntype = \"claude\"\n\n\
                        [[llm.providers]]\nname = \"local\"\ntype = \"ollama\"\n\n\
                        [[llm.providers]]\nname = \"second\"\ntype = \"ollama\"\n\n\
                        [[llm.providers]]\ntype = \"openai\"\n\n";

    fn migrate(body: &str) -> MigrationResult {
        migrate_acp_model_keys(&format!("{POOL}{body}")).unwrap()
    }

    #[test]
    fn type_prefixes_become_the_first_entry_of_the_type() {
        let result = migrate(
            "[acp]\navailable_models = [\n  \"ollama:qwen3:8b\", # local\n  \"claude:m\",\n]\n",
        );
        assert_eq!(result.changed_count, 2);
        assert!(result.output.contains("\"local:qwen3:8b\", # local"));
        assert!(result.output.contains("\"cloud:m\""));
        assert_eq!(result.sections_changed, ["acp"]);
    }

    #[test]
    fn entry_names_unknown_prefixes_and_bare_values_are_kept() {
        for body in [
            "[acp]\navailable_models = [\"SECOND:m\", \"openai:m\", \"nope:m\", \"bare\"]\n",
            "[acp]\navailable_models = []\n",
            "[acp]\nenabled = true\n",
            "[agent]\nname = \"z\"\n",
        ] {
            assert_eq!(migrate(body).changed_count, 0, "{body}");
        }
    }

    #[test]
    fn rewritten_duplicates_are_dropped_and_the_result_is_stable() {
        let first = migrate("[acp]\navailable_models = [\"ollama:a\", \"local:a\"]\n");
        assert_eq!(first.changed_count, 1);
        assert_eq!(first.output.matches("local:a").count(), 1);
        let second = migrate_acp_model_keys(&first.output).unwrap();
        assert_eq!(second.changed_count, 0);
        assert_eq!(second.output, first.output);
    }
}
