// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Mcp client config migration steps.
//!
//! Extracted from the former `migrate/mod.rs` monolith (#4874). Shared TOML helpers,
//! the [`Migration`](super::Migration) trait, and the [`MIGRATIONS`](super::MIGRATIONS)
//! registry remain in the parent module.

use super::{MigrateError, MigrationResult, insert_below_header, section_header_present};

/// Migrate `[[mcp.servers]]` entries to add `trust_level = "trusted"` for any entry
/// that lacks an explicit `trust_level`.
///
/// Before this PR all config-defined servers skipped SSRF validation (equivalent to
/// `trust_level = "trusted"`). Without migration, upgrading to the new default
/// (`Untrusted`) would silently break remote servers on private networks.
///
/// This function adds `trust_level = "trusted"` only to entries that are missing the
/// field, preserving entries that already have it set.
///
/// # Errors
///
/// Returns `MigrateError::Parse` if the TOML cannot be parsed.
pub fn migrate_mcp_trust_levels(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<toml_edit::DocumentMut>()?;
    let mut added = 0usize;

    let Some(mcp) = doc.get_mut("mcp").and_then(toml_edit::Item::as_table_mut) else {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    };

    let Some(servers) = mcp
        .get_mut("servers")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    else {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    };

    for entry in servers.iter_mut() {
        if !entry.contains_key("trust_level") {
            entry.insert(
                "trust_level",
                toml_edit::value(toml_edit::Value::from("trusted")),
            );
            added += 1;
        }
    }

    if added > 0 {
        eprintln!(
            "Migration: added trust_level = \"trusted\" to {added} [[mcp.servers]] \
             entr{} (preserving previous SSRF-skip behavior). \
             Review and adjust trust levels as needed.",
            if added == 1 { "y" } else { "ies" }
        );
    }

    Ok(MigrationResult {
        output: doc.to_string(),
        changed_count: added,
        sections_changed: if added > 0 {
            vec!["mcp.servers.trust_level".to_owned()]
        } else {
            Vec::new()
        },
    })
}

/// Add commented-out MCP elicitation keys to `[mcp]` section if absent (#3141).
///
/// All elicitation fields have `#[serde(default)]` so existing configs parse without changes.
///
/// Idempotent: the block is inserted only below an *active* `[mcp]` header line, never inside a
/// commented `# [mcp]` stub such as the one the `ConfigMigrator` catch-all pass writes (#6018).
///
/// # Errors
///
/// Returns `MigrateError::Parse` if the TOML cannot be parsed.
pub fn migrate_mcp_elicitation_config(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    // Idempotency: the written form is always commented, so a plain substring check catches
    // both the active and commented form of the key.
    if toml_src.contains("elicitation_enabled") {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }

    let comment = "# elicitation_enabled = false          \
        # opt-in: servers may request user input mid-task (#3141)\n\
        # elicitation_timeout = 120            # seconds to wait for user response\n\
        # elicitation_queue_capacity = 16      # beyond this limit requests are auto-declined\n\
        # elicitation_warn_sensitive_fields = true  # warn before prompting for password/token/etc.\n";
    let Some(output) = insert_below_header(toml_src, "mcp", comment) else {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    };

    Ok(MigrationResult {
        output,
        changed_count: 1,
        sections_changed: vec!["mcp.elicitation".to_owned()],
    })
}

/// Add a commented-out `max_connect_attempts` key under `[mcp]` if absent (#3568).
///
/// This key was introduced alongside the MCP startup auto-retry feature. All prior
/// configs omit it and get the default value of `3`. This migration surfaces the key
/// as a comment so users can discover and tune it.
///
/// Idempotent: the key is inserted only below an *active* `[mcp]` header line (#6018).
///
/// # Errors
///
/// Returns `Ok` with unchanged output when the key is already present or `[mcp]` is absent.
pub fn migrate_mcp_max_connect_attempts(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    if toml_src.contains("max_connect_attempts") {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }

    let comment = "# max_connect_attempts = 3  \
        # startup retry count per server (1 = no retry, 1..=10, backoff: 500ms/1s/2s/...)\n";
    let Some(output) = insert_below_header(toml_src, "mcp", comment) else {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    };

    Ok(MigrationResult {
        output,
        changed_count: 1,
        sections_changed: vec!["mcp".to_owned()],
    })
}

/// Add commented-out `startup_retry_backoff_ms` and `tool_timeout_secs` keys under `[mcp]`
/// if absent (#4004).
///
/// Both keys have `#[serde(default)]` and require no user action; this migration surfaces them
/// so operators can discover and tune the new retry and per-call timeout settings.
///
/// Idempotent: the keys are inserted only below an *active* `[mcp]` header line (#6018).
///
/// # Errors
///
/// Returns `Ok` with unchanged output when both keys are already present or `[mcp]` is absent.
pub fn migrate_mcp_retry_and_tool_timeout(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut comment = String::new();
    if !toml_src.contains("tool_timeout_secs") {
        comment.push_str(
            "# tool_timeout_secs = 60  \
             # per-call timeout for tools/call requests; when absent, per-server timeout is used\n",
        );
    }
    if !toml_src.contains("startup_retry_backoff_ms") {
        comment.push_str(
            "# startup_retry_backoff_ms = 1000  \
             # base backoff ms between startup retries (doubles per attempt, cap 8000 ms)\n",
        );
    }

    let output = (!comment.is_empty())
        .then(|| insert_below_header(toml_src, "mcp", &comment))
        .flatten();
    let Some(output) = output else {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    };

    Ok(MigrationResult {
        output,
        changed_count: 1,
        sections_changed: vec!["mcp".to_owned()],
    })
}

/// Add `media_passthrough = false` to every existing `[[mcp.servers]]` entry that lacks it,
/// and a commented-out `[mcp.media]` advisory block with pinned defaults, for configs that
/// predate the MCP image passthrough feature (spec-072, #6241).
///
/// Neither addition changes behavior: `media_passthrough` already defaults to `false` via
/// `#[serde(default)]`, and `[mcp.media]`'s caps only take effect for servers that opt in.
/// Both are surfaced for discoverability, mirroring [`migrate_mcp_trust_levels`]'s
/// array-of-tables write for the per-server flag and the standalone commented-block append
/// used by [`super::migrate_nli_config`] for the new section.
///
/// # Errors
///
/// Returns `MigrateError::Parse` if the TOML cannot be parsed.
pub fn migrate_mcp_media_config(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let mut doc = toml_src.parse::<toml_edit::DocumentMut>()?;
    let mut changed_count = 0usize;
    let mut sections_changed: Vec<String> = Vec::new();

    if let Some(servers) = doc
        .get_mut("mcp")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|mcp| mcp.get_mut("servers"))
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    {
        let mut added = 0usize;
        for entry in servers.iter_mut() {
            if !entry.contains_key("media_passthrough") {
                entry.insert("media_passthrough", toml_edit::value(false));
                added += 1;
            }
        }
        if added > 0 {
            changed_count += added;
            sections_changed.push("mcp.servers.media_passthrough".to_owned());
        }
    }

    let mut output = doc.to_string();

    let media_commented_present = output.lines().any(|l| l.trim() == "# [mcp.media]");
    if !section_header_present(&output, "mcp.media") && !media_commented_present {
        let block = "\n# Global caps for MCP image passthrough (spec-072). Applies to every\n\
             # server with media_passthrough = true.\n\
             # [mcp.media]\n\
             # max_image_bytes = 5242880       # 5 MiB\n\
             # max_dimension_px = 8192\n\
             # max_pixels = 64000000           # ~64 MP (decompression-bomb defense)\n\
             # max_images_per_result = 4\n\
             # max_images_per_turn = 8\n\
             # allowed_formats = [\"jpeg\", \"png\", \"gif\", \"webp\"]\n";
        output = format!("{}{}", output.trim_end(), block);
        changed_count += 1;
        sections_changed.push("mcp.media".to_owned());
    }

    Ok(MigrationResult {
        output,
        changed_count,
        sections_changed,
    })
}

/// Advisory block of [`migrate_mcp_oauth_client_config`].
const OAUTH_CLIENT_ADVISORY: &str = "\n# MCP OAuth client identity, for authorization servers without dynamic client\n\
     # registration. Place it below a server's [mcp.servers.oauth] table. The secret is\n\
     # read from the age vault; only its key name is written here.\n\
     # [mcp.servers.oauth.client]\n\
     # type = \"pre_registered\"   # dynamic (default) | pre_registered | metadata_document\n\
     # client_id = \"<issued by the authorization server>\"\n\
     # client_secret_key = \"ZEPH_MCP_CLIENT_SECRET_<SERVER>\"   # confidential clients only\n\
     # issuer = \"https://auth.example.com\"                     # required with client_secret_key\n\
     # url = \"https://example.com/client.json\"                 # metadata_document only\n";

/// Append a commented `[mcp.servers.oauth.client]` example to configs that already use MCP
/// OAuth (#6914).
///
/// Behavior is unchanged: an absent table means dynamic client registration.
///
/// # Errors
///
/// Returns `MigrateError::Parse` if the TOML cannot be parsed.
pub fn migrate_mcp_oauth_client_config(toml_src: &str) -> Result<MigrationResult, MigrateError> {
    let doc = toml_src.parse::<toml_edit::DocumentMut>()?;
    let oauth_tables: Vec<_> = doc
        .get("mcp")
        .and_then(toml_edit::Item::as_table)
        .and_then(|mcp| mcp.get("servers"))
        .and_then(toml_edit::Item::as_array_of_tables)
        .into_iter()
        .flatten()
        .filter_map(|server| server.get("oauth")?.as_table_like())
        .collect();

    let documented = toml_src
        .lines()
        .any(|line| line.trim() == "# [mcp.servers.oauth.client]");
    let configured = oauth_tables
        .iter()
        .any(|oauth| oauth.contains_key("client"));
    if oauth_tables.is_empty() || documented || configured {
        return Ok(MigrationResult {
            output: toml_src.to_owned(),
            changed_count: 0,
            sections_changed: Vec::new(),
        });
    }

    Ok(MigrationResult {
        output: format!("{}\n{OAUTH_CLIENT_ADVISORY}", toml_src.trim_end()),
        changed_count: 1,
        sections_changed: vec!["mcp.servers.oauth.client".to_owned()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OAUTH_SERVER: &str = "[[mcp.servers]]\nid = \"a\"\nurl = \"https://a.example.com\"\n\n\
         [mcp.servers.oauth]\nenabled = true\n";

    #[test]
    fn oauth_client_advisory_is_added_once() {
        let first = migrate_mcp_oauth_client_config(OAUTH_SERVER).unwrap();
        assert_eq!(first.changed_count, 1);
        assert!(first.output.starts_with(OAUTH_SERVER.trim_end()));
        assert!(first.output.parse::<toml_edit::DocumentMut>().is_ok());

        let second = migrate_mcp_oauth_client_config(&first.output).unwrap();
        assert_eq!(second.changed_count, 0);
        assert_eq!(second.output, first.output);
    }

    #[test]
    fn oauth_client_advisory_leaves_other_configs_alone() {
        let configured =
            format!("{OAUTH_SERVER}\n[mcp.servers.oauth.client]\ntype = \"dynamic\"\n");
        for src in [
            "",
            "[mcp]\nallowed_commands = []\n",
            "[[mcp.servers]]\nid = \"a\"\ncommand = \"npx\"\n",
            configured.as_str(),
        ] {
            let result = migrate_mcp_oauth_client_config(src).unwrap();
            assert_eq!(result.changed_count, 0, "{src}");
            assert_eq!(result.output, src);
        }
    }

    #[test]
    fn oauth_client_table_parses_for_every_identity() {
        use crate::{McpOAuthClient, McpOAuthConfig, PreRegisteredAuth};

        let parse = |client: &str| {
            toml::from_str::<McpOAuthConfig>(&format!("enabled = true\n[client]\n{client}"))
        };

        assert_eq!(
            toml::from_str::<McpOAuthConfig>("enabled = true")
                .unwrap()
                .client,
            McpOAuthClient::Dynamic
        );
        let public = parse("type = \"pre_registered\"\nclient_id = \"zeph\"").unwrap();
        assert!(matches!(
            public.client,
            McpOAuthClient::PreRegistered {
                auth: PreRegisteredAuth::Public { issuer: None },
                ..
            }
        ));
        let confidential = parse(
            "type = \"pre_registered\"\nclient_id = \"zeph\"\nclient_secret_key = \"KEY\"\n\
             issuer = \"https://auth.example.com\"",
        )
        .unwrap();
        let written = toml::to_string(&confidential).unwrap();
        assert_eq!(
            toml::from_str::<McpOAuthConfig>(&written).unwrap().client,
            confidential.client
        );
        let document = "type = \"metadata_document\"\nurl = \"https://example.com/c.json\"";
        let config = parse(document).unwrap();
        let written = toml::to_string(&config).unwrap();
        assert_eq!(
            toml::from_str::<McpOAuthConfig>(&written).unwrap().client,
            config.client
        );

        for rejected in [
            "type = \"pre_registered\"",
            "type = \"pre_registered\"\nclient_id = \"a\"\nclient_secret_key = \"K\"",
            "type = \"pre_registered\"\nclient_id = \"a\"\nissuer = \"http://auth.example.com\"",
            "type = \"pre_registered\"\nclient_id = \"a\"\nissuer = \"https://a.example/?q=1\"",
            "type = \"pre_registered\"\nclient_id = \" \"",
            "type = \"pre_registered\"\nclient_id = \"a\"\nclient_secret = \"value\"",
            "type = \"pre_registered\"\nclient_id = \"a\"\nurl = \"https://example.com/c.json\"",
            "type = \"metadata_document\"\nurl = \"http://example.com/c.json\"",
            "type = \"metadata_document\"\nurl = \"https://example.com\"",
            "type = \"metadata_document\"\nurl = \"https://user:pw@example.com/c.json\"",
            "client_id = \"a\"",
        ] {
            assert!(parse(rejected).is_err(), "{rejected}");
        }
    }
}
