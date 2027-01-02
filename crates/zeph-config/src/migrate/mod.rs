// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Config migration: add missing parameters from the canonical reference as commented-out entries.
//!
//! The canonical reference is the checked-in `config/default.toml` file embedded at compile time.
//! Missing sections and keys are added as `# key = default_value` comments so users can discover
//! and enable them without hunting through documentation.

use regex::Regex;
use toml_edit::{Array, DocumentMut, Item, Table, Value};

// ── Submodules: migration steps grouped by subsystem (#4874) ─────────────────────────────────────
mod acp_models;
mod features;
mod infra;
mod integrity;
mod llm;
mod mcp;
mod memory;
mod plugins;
mod security;
mod serve;
mod session;
mod subagent;
mod tools;

/// Regex matching the `[section]` header line with its optional comment and line break, so that
/// subtables such as `[section.sub]` do not match.
#[expect(
    clippy::expect_used,
    reason = "a constant frame around an escaped name always compiles"
)]
fn section_header_regex(section: &str) -> Regex {
    Regex::new(&format!(
        r"(?m)^[ \t]*\[{}\][ \t]*(?:#[^\r\n]*)?\r?\n",
        regex::escape(section)
    ))
    .expect("static pattern")
}

pub use acp_models::migrate_acp_model_keys;
pub use features::{
    migrate_autodream_config, migrate_caveman_config, migrate_compression_predictor_config,
    migrate_correction_confidence_calibration, migrate_deep_link_config,
    migrate_five_signal_config, migrate_goals_auto_check, migrate_goals_config,
    migrate_interaction_config, migrate_knowledge_config, migrate_magic_docs_config,
    migrate_microcompact_config, migrate_orchestration_asset_sensitivity,
    migrate_orchestration_command_config, migrate_orchestration_ensemble,
    migrate_orchestration_idle_timeout, migrate_orchestration_persistence,
    migrate_orchestration_whole_plan_verifier_timeout, migrate_rate_limit_advisory,
    migrate_skill_state_config, migrate_skill_trust_require_check, migrate_skills_registry,
    migrate_telegram_allowed_user_ids, migrate_telegram_expandable_blockquote_config,
    migrate_tui_delights, migrate_tui_mouse, migrate_tui_panel_sizing, migrate_tui_theme_config,
    migrate_tui_theme_defaults,
};
/// Crate-internal: re-exported only so `migrate/tests.rs` can reach it via `super::*`.
#[cfg(test)]
pub(crate) use infra::is_unsafe_shared_topology;
pub use infra::{
    migrate_a2a_card_trust_config, migrate_a2a_server_remove_inert_fields, migrate_database_url,
    migrate_durable_config, migrate_durable_hwm_advisory, migrate_durable_key_rotation,
    migrate_durable_shared_db, migrate_durable_stale_running_after_secs, migrate_egress_config,
    migrate_nli_config, migrate_otel_filter, migrate_pii_filter_names, migrate_sandbox_config,
    migrate_sandbox_egress_filter, migrate_scheduler_daemon_config, migrate_secret_masking_config,
    migrate_shadow_sentinel_config, migrate_shell_transactional, migrate_supervisor_config,
    migrate_telemetry_config, migrate_trace_metadata, migrate_vigil_config,
    migrate_worktree_config, migrate_worktree_git_timeout, migrate_worktree_quota_fields,
};
pub use integrity::migrate_integrity_config;
/// Advisory `GonkaGate` migration is crate-internal (registered via the [`MIGRATIONS`] registry).
pub(crate) use llm::migrate_gonkagate_to_gonka;
pub use llm::{
    migrate_claude_compaction_trigger, migrate_claude_speed, migrate_cocoon_provider_notice,
    migrate_cocoon_show_balance, migrate_embed_provider_rename, migrate_eval_model_to_provider,
    migrate_llm_stream_limits, migrate_llm_to_providers,
    migrate_orchestration_orchestrator_provider, migrate_planner_max_tokens_default,
    migrate_planner_model_to_provider, migrate_provider_max_concurrent,
    migrate_retired_claude_sonnet_model, migrate_stt_to_provider,
};
pub use mcp::{
    migrate_mcp_elicitation_config, migrate_mcp_max_connect_attempts, migrate_mcp_media_config,
    migrate_mcp_oauth_client_config, migrate_mcp_retry_and_tool_timeout, migrate_mcp_trust_levels,
};
pub use memory::{
    migrate_fidelity_timeout_defaults, migrate_focus_auto_consolidate_min_window,
    migrate_forgetting_config, migrate_memory_consent_gate_config, migrate_memory_context_layout,
    migrate_memory_graph_config, migrate_memory_graph_recall_include_imported,
    migrate_memory_hebbian_config, migrate_memory_hebbian_consolidation_config,
    migrate_memory_hebbian_spread_config, migrate_memory_persona_config,
    migrate_memory_reasoning_config, migrate_memory_reasoning_judge_config,
    migrate_memory_retrieval_config, migrate_memory_retrieval_query_bias,
    migrate_memory_store_config, migrate_memory_store_max_namespace_rows,
    migrate_memory_type_aware_compose_config, migrate_qdrant_api_key, migrate_qdrant_timeout_secs,
};
pub use plugins::migrate_plugins_reputation_config;
pub use security::{
    migrate_pii_ner_max_bytes, migrate_pii_wizard_opt_out, migrate_security_provider_refs,
    migrate_trajectory_inheritance_factor, migrate_trajectory_tool_pairs,
    migrate_unattended_confirmation,
};
pub use serve::migrate_serve_config;
pub use session::{
    migrate_acp_auth_clients_config, migrate_acp_ide_mcp_config, migrate_acp_network_auto_approve,
    migrate_acp_subagents_config, migrate_hooks_permission_denied_config,
    migrate_hooks_turn_complete_config, migrate_session_persist_provider_overrides,
    migrate_session_persistence_config, migrate_session_provider_persistence,
    migrate_session_recap_config, migrate_session_resume_config,
};
pub use subagent::{
    migrate_agents_delegation_mode, migrate_agents_instructions,
    migrate_agents_max_spawns_per_session, migrate_agents_peer_messaging_config,
};
pub use tools::{
    migrate_agent_budget_hint, migrate_agent_retry_to_tools_retry, migrate_agent_time_reminder,
    migrate_overflow_max_per_call_override, migrate_policy_provider_and_utility_window,
    migrate_quality_config, migrate_search_config, migrate_shell_checkpoints_config,
    migrate_shell_risk_chain_window_turns, migrate_tools_compression_config,
    migrate_utility_high_gain_tools,
};

/// Returns `true` when `name` is an active (non-commented) TOML section header in `src`.
///
/// Correctly handles:
/// - Exact bare header: `[name]` on its own line.
/// - Inline comment: `[name] # remark` — header is active.
/// - Implicit subtable parent: `[name.foo]` implies `[name]` is active.
/// - Spaced or quoted keys: `[ name ]` and `["name"]` are the same header as `[name]`.
/// - Commented header: `# [name]` — returns `false`.
///
/// # Examples
///
/// ```
/// use zeph_config::migrate::section_header_present;
///
/// assert!(section_header_present("[ \"memory\" . graph ]", "memory"));
/// assert!(!section_header_present("# [memory]", "memory"));
/// ```
#[must_use]
pub fn section_header_present(src: &str, name: &str) -> bool {
    src.lines()
        .filter_map(header_keys)
        .any(|keys| keys.len() >= name.split('.').count() && keys_start_with(&keys, name))
}

/// Keys of a `[table]` header line, so that `[ a . "b" ]  # note` reads as `a`, `b`.
///
/// `None` for every other line, array-of-tables headers and commented headers included.
fn header_keys(line: &str) -> Option<Vec<toml_edit::Key>> {
    let body = line.trim().strip_prefix('[')?;
    if body.starts_with('[') {
        return None;
    }
    // A quoted key may contain `]`, so try each one until the keys before it parse.
    body.match_indices(']').find_map(|(close, bracket)| {
        let (keys, tail) = body.split_at_checked(close)?;
        let rest = tail.strip_prefix(bracket)?.trim_start();
        if !rest.is_empty() && !rest.starts_with('#') {
            return None;
        }
        toml_edit::Key::parse(keys).ok()
    })
}

fn keys_start_with(keys: &[toml_edit::Key], dotted: &str) -> bool {
    dotted
        .split('.')
        .zip(keys)
        .all(|(part, key)| key.get() == part)
}

/// Canonical section ordering for top-level keys in the output document.
static CANONICAL_ORDER: &[&str] = &[
    "agent",
    "llm",
    "skills",
    "memory",
    "index",
    "tools",
    "mcp",
    "telegram",
    "discord",
    "slack",
    "a2a",
    "acp",
    "gateway",
    "metrics",
    "daemon",
    "scheduler",
    "orchestration",
    "classifiers",
    "security",
    "vault",
    "timeouts",
    "cost",
    "debug",
    "logging",
    "notifications",
    "tui",
    "agents",
    "experiments",
    "lsp",
    "telemetry",
    "session",
    "deep_link",
];

/// Error type for migration failures.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// Failed to parse the user's config.
    #[error("failed to parse input config: {0}")]
    Parse(#[from] toml_edit::TomlError),
    /// Failed to parse the embedded reference config (should never happen in practice).
    #[error("failed to parse reference config: {0}")]
    Reference(toml_edit::TomlError),
    /// The document structure is inconsistent (e.g. `[llm.stt].model` exists but `[llm]` table
    /// cannot be obtained as a mutable table — can happen when `[llm]` is absent or not a table).
    #[error("migration failed: invalid TOML structure — {0}")]
    InvalidStructure(&'static str),
}

/// Result of a migration operation.
#[derive(Debug)]
pub struct MigrationResult {
    /// The migrated TOML document as a string.
    pub output: String,
    /// Number of top-level keys or sub-keys modified (added or removed) during migration.
    pub changed_count: usize,
    /// Names of top-level sections that were modified (added or removed).
    pub sections_changed: Vec<String>,
}

/// Migrates a user config by adding missing parameters as commented-out entries.
///
/// The canonical reference is embedded from `config/default.toml` at compile time.
/// User values are never modified; only missing keys are appended as comments.
pub struct ConfigMigrator {
    reference_src: &'static str,
}

impl Default for ConfigMigrator {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigMigrator {
    /// Create a new migrator using the embedded canonical reference config.
    #[must_use]
    pub fn new() -> Self {
        Self {
            reference_src: include_str!("../../config/default.toml"),
        }
    }

    /// Migrate `user_toml`: add missing parameters from the reference as commented-out entries.
    ///
    /// # Errors
    ///
    /// Returns `MigrateError::Parse` if the user's TOML is invalid.
    /// Returns `MigrateError::Reference` if the embedded reference TOML cannot be parsed.
    pub fn migrate(&self, user_toml: &str) -> Result<MigrationResult, MigrateError> {
        let reference_doc = self
            .reference_src
            .parse::<DocumentMut>()
            .map_err(MigrateError::Reference)?;
        let mut user_doc = user_toml.parse::<DocumentMut>()?;

        let mut changed_count = 0usize;
        let mut sections_changed: Vec<String> = Vec::new();
        // Collected scalar/sub-table comment lines to insert after rendering.
        // Each entry: (section_key, comment_line).
        let mut pending_comments: Vec<(String, String)> = Vec::new();

        // Walk the reference top-level keys.
        for (key, ref_item) in reference_doc.as_table() {
            if let Some(ref_table) = ref_item.as_table() {
                if user_doc.contains_key(key) {
                    // Section exists — merge missing sub-keys.
                    if let Some(user_table) = user_doc.get_mut(key).and_then(Item::as_table_mut) {
                        let (n, comments) =
                            merge_table_commented(user_table, ref_table, key, user_toml);
                        changed_count += n;
                        pending_comments.extend(comments);
                    }
                } else {
                    // Entire section is missing — record for textual append after rendering.
                    // Idempotency: skip if a commented block for this section was already appended.
                    if user_toml.contains(&format!("# [{key}]")) {
                        continue;
                    }
                    let commented = commented_table_block(key, ref_table);
                    if !commented.is_empty() {
                        sections_changed.push(key.to_owned());
                    }
                    changed_count += 1;
                }
            } else {
                // Top-level scalar/array key.
                if !user_doc.contains_key(key) {
                    let raw = format_commented_item(key, ref_item);
                    if !raw.is_empty() {
                        sections_changed.push(format!("__scalar__{key}"));
                        changed_count += 1;
                    }
                }
            }
        }

        // Render the user doc as-is first.
        let user_str = user_doc.to_string();

        // Insert collected scalar/sub-table comment lines via raw text operations.
        // This avoids toml_edit decor roundtrip loss — guards check the rendered string.
        let mut output = user_str;
        for (section_key, comment_line) in &pending_comments {
            if !section_body(&output, section_key).contains(comment_line.trim()) {
                output = insert_after_section(&output, section_key, comment_line);
            }
        }

        // Append missing sections as raw commented text at the end.
        for key in &sections_changed {
            if let Some(scalar_key) = key.strip_prefix("__scalar__") {
                if let Some(ref_item) = reference_doc.get(scalar_key) {
                    let raw = format_commented_item(scalar_key, ref_item);
                    if !raw.is_empty() {
                        output.push('\n');
                        output.push_str(&raw);
                        output.push('\n');
                    }
                }
            } else if let Some(ref_table) = reference_doc.get(key.as_str()).and_then(Item::as_table)
            {
                let block = commented_table_block(key, ref_table);
                if !block.is_empty() {
                    output.push('\n');
                    output.push_str(&block);
                }
            }
        }

        // Reorder top-level sections by canonical order.
        output = reorder_sections(&output, CANONICAL_ORDER);

        // Resolve sections_changed to only real section names (not scalars).
        let sections_changed_clean: Vec<String> = sections_changed
            .into_iter()
            .filter(|k| !k.starts_with("__scalar__"))
            .collect();

        Ok(MigrationResult {
            output,
            changed_count,
            sections_changed: sections_changed_clean,
        })
    }
}

/// Merge missing keys from `ref_table` into `user_table` as commented-out entries.
///
/// Returns `(count, comment_lines)` where `comment_lines` is a list of
/// `(section_key, comment_line)` pairs to be inserted into the rendered output.
/// Using raw-string insertion avoids `toml_edit` decor roundtrip loss.
///
/// A table that exists only through its subtables gets its `[section]` header when it receives
/// scalar comments, so they sit in the right table and are recognised on the next run. A table
/// defined by dotted keys cannot take a header, so it receives no scalar comments.
fn merge_table_commented(
    user_table: &mut Table,
    ref_table: &Table,
    section_key: &str,
    user_toml: &str,
) -> (usize, Vec<(String, String)>) {
    let mut count = 0usize;
    let mut comments: Vec<(String, String)> = Vec::new();
    let mut needs_header = false;
    for (key, ref_item) in ref_table {
        if ref_item.is_table() {
            if user_table.contains_key(key) {
                let pair = (
                    user_table.get_mut(key).and_then(Item::as_table_mut),
                    ref_item.as_table(),
                );
                if let (Some(user_sub_table), Some(ref_sub_table)) = pair {
                    let sub_key = format!("{section_key}.{key}");
                    let (n, c) =
                        merge_table_commented(user_sub_table, ref_sub_table, &sub_key, user_toml);
                    count += n;
                    comments.extend(c);
                }
            } else if let Some(ref_sub_table) = ref_item.as_table() {
                // Sub-table missing from user config — collect as raw commented block.
                let dotted = format!("{section_key}.{key}");
                let marker = format!("# [{dotted}]");
                if !user_toml.contains(&marker) {
                    let block = commented_table_block(&dotted, ref_sub_table);
                    if !block.is_empty() {
                        comments.push((section_key.to_owned(), format!("\n{block}")));
                        count += 1;
                    }
                }
            }
        } else if ref_item.is_array_of_tables() {
            // Never inject array-of-tables entries — they are user-defined.
        } else {
            // Scalar/array value — check if already present (as value or as comment).
            if !user_table.contains_key(key) && !user_table.is_dotted() {
                let raw_value = ref_item.as_value().map_or_default(value_to_toml_string);
                if !raw_value.is_empty() {
                    let comment_line = format!("# {key} = {raw_value}\n");
                    // Scope the guard to the target section body so that an identical key
                    // name in another section does not suppress this insertion.
                    if !section_body(user_toml, section_key).contains(comment_line.trim()) {
                        comments.push((section_key.to_owned(), comment_line));
                        count += 1;
                        needs_header = true;
                    }
                }
            }
        }
    }
    if needs_header {
        user_table.set_implicit(false);
    }
    (count, comments)
}

/// Byte range of `[section]` in `doc`: from the start of its header line to the start of the next
/// `[...]` header (or the end of the document).
///
/// Header lines are recognised only at bracket depth 0 outside multi-line string values, so a
/// `[memory]` inside a comment, a string or a multi-line array is never mistaken for the section.
fn section_span(doc: &str, section: &str) -> Option<std::ops::Range<usize>> {
    let parts = section.split('.').count();
    let mut lines = top_level_lines(doc);
    let start = lines.find(|(_, line)| {
        header_keys(line).is_some_and(|keys| keys.len() == parts && keys_start_with(&keys, section))
    })?;
    let end = lines
        .find(|(_, line)| line.trim_start().starts_with('['))
        .map_or(doc.len(), |(offset, _)| offset);
    Some(start.0..end)
}

/// Lexical state carried from one line of a TOML document to the next.
#[derive(Debug, Clone, Copy, Default)]
struct ScanState {
    /// Multi-line string delimiter still open.
    open_string: Option<&'static str>,
    /// Nesting depth of `[` brackets (multi-line arrays) outside strings and comments.
    depth: usize,
}

impl ScanState {
    fn at_top_level(self) -> bool {
        self.open_string.is_none() && self.depth == 0
    }
}

/// Lines of `doc` that begin at bracket depth 0 outside a multi-line string, with their byte
/// offsets. Rows of a multi-line array (`  [3],`) are therefore never reported.
fn top_level_lines(doc: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut state = ScanState::default();
    let mut offset = 0;
    doc.split_inclusive('\n').filter_map(move |line| {
        let at = offset;
        offset += line.len();
        let starts_at_top = state.at_top_level();
        state = scan_line(line, state);
        starts_at_top.then_some((at, line.trim_end_matches(['\r', '\n'])))
    })
}

/// Byte index of the closing `delim` in `rest`; backslash escapes are honoured in `"""` strings.
#[expect(
    clippy::string_slice,
    reason = "offsets come from char_indices on the same string"
)]
fn find_string_close(rest: &str, delim: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in rest.char_indices() {
        if escaped {
            escaped = false;
        } else if delim == "\"\"\"" && c == '\\' {
            escaped = true;
        } else if rest[i..].starts_with(delim) {
            return Some(i);
        }
    }
    None
}

/// State at the end of `line`, given the state before it.
///
/// Quoted keys and values are skipped as units, so a `#` or bracket inside quotes (`[a."x#1"]`)
/// neither starts a comment nor changes the depth.
#[expect(
    clippy::string_slice,
    reason = "offsets come from find on the same string and delimiters are ASCII"
)]
fn scan_line(line: &str, mut state: ScanState) -> ScanState {
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(delim) = state.open_string {
            let Some(i) = find_string_close(rest, delim) else {
                return state;
            };
            state.open_string = None;
            rest = &rest[i + delim.len()..];
            continue;
        }
        let Some(i) = rest.find(['#', '"', '\'', '[', ']']) else {
            return state;
        };
        let (token, tail) = rest[i..].split_at(1);
        match token {
            "#" => return state,
            "[" => {
                state.depth += 1;
                rest = tail;
            }
            "]" => {
                state.depth = state.depth.saturating_sub(1);
                rest = tail;
            }
            q => {
                if rest[i..].starts_with(&q.repeat(3)) {
                    state.open_string = Some(if q == "\"" { "\"\"\"" } else { "\'\'\'" });
                    rest = &rest[i + 3..];
                } else {
                    rest = skip_single_line_string(tail, q);
                }
            }
        }
    }
    state
}

/// Remainder of a single-line string after its opening quote `q`.
#[expect(
    clippy::string_slice,
    reason = "offsets come from char_indices on the same string"
)]
fn skip_single_line_string<'a>(tail: &'a str, q: &str) -> &'a str {
    let mut escaped = false;
    for (i, c) in tail.char_indices() {
        if q == "\"" && c == '\\' && !escaped {
            escaped = true;
            continue;
        }
        if !escaped && tail[i..].starts_with(q) {
            return &tail[i + q.len()..];
        }
        escaped = false;
    }
    ""
}

/// Return the body of `[section]` in `doc` — the text between the section header line
/// and the next top-level `[...]` header (or end of document).
///
/// Used to scope idempotency guards to a single section so that a comment present in
/// one section does not suppress insertion into a different section with the same key name.
#[expect(
    clippy::string_slice,
    reason = "offsets come from find and section_span on the same string"
)]
fn section_body<'a>(doc: &'a str, section: &str) -> &'a str {
    section_span(doc, section).map_or("", |span| {
        let header_end = doc[span.start..]
            .find('\n')
            .map_or(span.end, |i| span.start + i + 1);
        &doc[header_end.min(span.end)..span.end]
    })
}

/// Insert `text` after the last line belonging to `[section_name]` and before the next
/// top-level `[section]` header (or at the end of the file if no such header follows).
///
/// This is a purely textual operation: it does not parse TOML, making it immune to
/// `toml_edit` decor round-trip loss. The header is matched at the start of a line outside
/// multi-line strings; when it is absent (the table is implicit, or only mentioned in a comment
/// or string) the text is appended at the end of the file.
#[expect(
    clippy::string_slice,
    reason = "insert_pos comes from section_span on the same string"
)]
fn insert_after_section(raw: &str, section_name: &str, text: &str) -> String {
    let insert_pos = section_span(raw, section_name).map_or(raw.len(), |span| span.end);
    let mut out = String::with_capacity(raw.len() + text.len() + 1);
    out.push_str(&raw[..insert_pos]);
    if insert_pos == raw.len() && !raw.is_empty() && !raw.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(text);
    out.push_str(&raw[insert_pos..]);
    out
}

/// Insert the newline-terminated `text` directly below the `[section]` header line, using that
/// line's ending.
///
/// Returns `None` when the section has no header line of its own, so a caller cannot report a
/// change that did not happen.
fn insert_below_header(raw: &str, section: &str, text: &str) -> Option<String> {
    let (before, from_header) = raw.split_at_checked(section_span(raw, section)?.start)?;
    let header = from_header.split_inclusive('\n').next()?;
    let body = from_header.strip_prefix(header)?;
    let eol = if header.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let missing_eol = if header.ends_with('\n') { "" } else { eol };
    let text = text.replace('\n', eol);
    Some(format!("{before}{header}{missing_eol}{text}{body}"))
}

/// Format a reference item as a commented TOML line: `# key = value`.
fn format_commented_item(key: &str, item: &Item) -> String {
    if let Some(val) = item.as_value() {
        let raw = value_to_toml_string(val);
        if !raw.is_empty() {
            return format!("# {key} = {raw}\n");
        }
    }
    String::new()
}

/// Render a table as a commented-out TOML block with arbitrary nesting depth.
///
/// `section_name` is the full dotted path (e.g. `security.content_isolation`).
/// Returns an empty string if the table has no renderable content.
fn commented_table_block(section_name: &str, table: &Table) -> String {
    use std::fmt::Write as _;

    let mut lines = format!("# [{section_name}]\n");

    for (key, item) in table {
        if item.is_table() {
            if let Some(sub_table) = item.as_table() {
                let sub_name = format!("{section_name}.{key}");
                let sub_block = commented_table_block(&sub_name, sub_table);
                if !sub_block.is_empty() {
                    lines.push('\n');
                    lines.push_str(&sub_block);
                }
            }
        } else if item.is_array_of_tables() {
            // Skip — user configures these manually (e.g. `[[mcp.servers]]`).
        } else if let Some(val) = item.as_value() {
            let raw = value_to_toml_string(val);
            if !raw.is_empty() {
                let _ = writeln!(lines, "# {key} = {raw}");
            }
        }
    }

    // Return empty if we only wrote the section header with no content.
    if lines.trim() == format!("[{section_name}]") {
        return String::new();
    }
    lines
}

/// Convert a `toml_edit::Value` to its TOML string representation.
fn value_to_toml_string(val: &Value) -> String {
    match val {
        Value::String(s) => {
            let inner = s.value();
            format!("\"{inner}\"")
        }
        Value::Integer(i) => i.value().to_string(),
        Value::Float(f) => {
            let v = f.value();
            // Use representation that round-trips exactly.
            if v.fract() == 0.0 {
                format!("{v:.1}")
            } else {
                format!("{v}")
            }
        }
        Value::Boolean(b) => b.value().to_string(),
        Value::Array(arr) => format_array(arr),
        Value::InlineTable(t) => {
            let pairs: Vec<String> = t
                .iter()
                .map(|(k, v)| format!("{k} = {}", value_to_toml_string(v)))
                .collect();
            format!("{{ {} }}", pairs.join(", "))
        }
        Value::Datetime(dt) => dt.value().to_string(),
    }
}

fn format_array(arr: &Array) -> String {
    if arr.is_empty() {
        return "[]".to_owned();
    }
    let items: Vec<String> = arr.iter().map(value_to_toml_string).collect();
    format!("[{}]", items.join(", "))
}

/// Reorder top-level sections of a TOML document string by the canonical order.
///
/// Sections not in the canonical list are placed at the end, preserving their relative order.
/// This operates on the raw string rather than the parsed document to preserve comments that
/// would otherwise be dropped by `toml_edit`'s round-trip.
fn reorder_sections(toml_str: &str, canonical_order: &[&str]) -> String {
    let sections = split_into_sections(toml_str);
    if sections.is_empty() {
        return toml_str.to_owned();
    }

    // Each entry is (header, content). Empty header = preamble block.
    let preamble_block = sections
        .iter()
        .find(|(h, _)| h.is_empty())
        .map_or("", |(_, c)| c.as_str());

    let section_map: Vec<(&str, &str)> = sections
        .iter()
        .filter(|(h, _)| !h.is_empty())
        .map(|(h, c)| (h.as_str(), c.as_str()))
        .collect();

    let mut out = String::new();
    if !preamble_block.is_empty() {
        out.push_str(preamble_block);
    }

    let mut emitted: Vec<bool> = vec![false; section_map.len()];

    for &canon in canonical_order {
        for (&(header, content), done) in section_map.iter().zip(&mut emitted) {
            let section_name = extract_section_name(header);
            let top_level = section_name
                .split('.')
                .next()
                .unwrap_or("")
                .trim_start_matches('#')
                .trim();
            if top_level == canon && !*done {
                out.push_str(content);
                *done = true;
            }
        }
    }

    // Append sections not in canonical order.
    for (&(_, content), &done) in section_map.iter().zip(&emitted) {
        if !done {
            out.push_str(content);
        }
    }

    out
}

/// Extract the section name from a section header line (e.g. `[agent]` → `agent`).
fn extract_section_name(header: &str) -> &str {
    // Strip leading `# ` for commented headers.
    let trimmed = header.trim().trim_start_matches("# ");
    // Strip `[` and `]`.
    if let Some(inner) = trimmed.strip_prefix('[')
        && let Some((name, _)) = inner.split_once(']')
    {
        return name;
    }
    trimmed
}

/// Split a TOML string into `(header_line, full_block)` pairs.
///
/// The first element may have an empty header representing the preamble.
fn split_into_sections(toml_str: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current_header = String::new();
    let mut current_content = String::new();

    for line in toml_str.lines() {
        let trimmed = line.trim();
        if is_top_level_section_header(trimmed) {
            sections.push((current_header.clone(), current_content.clone()));
            trimmed.clone_into(&mut current_header);
            line.clone_into(&mut current_content);
            current_content.push('\n');
        } else {
            current_content.push_str(line);
            current_content.push('\n');
        }
    }

    // Push the last section.
    if !current_header.is_empty() || !current_content.is_empty() {
        sections.push((current_header, current_content));
    }

    sections
}

/// Determine if a line is a real (non-commented) top-level section header.
///
/// Top-level means `[name]` with no dots. Commented headers like `# [name]`
/// are NOT treated as section boundaries — they are migrator-generated hints.
fn is_top_level_section_header(line: &str) -> bool {
    if !line.starts_with("[[")
        && let Some(inner) = line.strip_prefix('[')
        && let Some((name, _)) = inner.split_once(']')
    {
        return !name.contains('.');
    }
    false
}

/// A single idempotent config migration step.
///
/// Each impl wraps one of the free-standing `migrate_*` functions and gives it a stable
/// name used in logs and test assertions. The trait is object-safe so that steps can be
/// stored in a `Vec<Box<dyn Migration + Send + Sync>>`.
///
/// # Contract for implementors
///
/// - `apply` **must** be idempotent: calling it twice on the same source must return the
///   same output as calling it once.
/// - On a no-op (nothing to migrate), `apply` returns a [`MigrationResult`] with
///   `changed_count == 0`.
///
/// # Examples
///
/// ```rust
/// use zeph_config::migrate::{Migration, MIGRATIONS};
///
/// // The registry is ordered chronologically; apply each step in sequence.
/// let mut toml = "[agent]\nname = \"zeph\"\n".to_owned();
/// for m in MIGRATIONS.iter() {
///     toml = m.apply(&toml).expect("migration failed").output;
/// }
/// ```
pub trait Migration: Send + Sync {
    /// Human-readable identifier used in diagnostics and ordering assertions.
    fn name(&self) -> &'static str;

    /// Apply this migration step to `toml_src`.
    ///
    /// # Errors
    ///
    /// Propagates any [`MigrateError`] from the underlying free function.
    fn apply(&self, toml_src: &str) -> Result<MigrationResult, MigrateError>;
}

mod steps;
use steps::{
    MigrateA2aCardTrustConfig, MigrateA2aServerRemoveInertFields, MigrateAcpAuthClientsConfig,
    MigrateAcpIdeMcpConfig, MigrateAcpModelKeys, MigrateAcpNetworkAutoApprove,
    MigrateAcpSubagentsConfig, MigrateAgentBudgetHint, MigrateAgentRetryToToolsRetry,
    MigrateAgentTimeReminder, MigrateAgentsDelegationMode, MigrateAgentsInstructions,
    MigrateAgentsMaxSpawnsPerSession, MigrateAgentsPeerMessagingConfig, MigrateAutodreamConfig,
    MigrateCavemanConfig, MigrateClaudeCompactionTrigger, MigrateClaudeSpeed,
    MigrateCocoonProviderNotice, MigrateCocoonShowBalance, MigrateCompressionPredictorConfig,
    MigrateCorrectionConfidenceCalibration, MigrateDatabaseUrl, MigrateDeepLinkConfig,
    MigrateDurableConfig, MigrateDurableHwmAdvisory, MigrateDurableKeyRotation,
    MigrateDurableSharedDb, MigrateDurableStaleRunningAfterSecs, MigrateEgressConfig,
    MigrateEmbedProviderRename, MigrateEvalModelToProvider, MigrateFidelityTimeoutDefaults,
    MigrateFiveSignalConfig, MigrateFocusAutoConsolidateMinWindow, MigrateForgettingConfig,
    MigrateGoalsAutoCheck, MigrateGoalsConfig, MigrateGonkagateToGonka,
    MigrateHooksPermissionDeniedConfig, MigrateHooksTurnComplete, MigrateIntegrityConfig,
    MigrateInteractionConfig, MigrateKnowledgeConfig, MigrateLlmStreamLimits,
    MigrateMagicDocsConfig, MigrateMcpElicitationConfig, MigrateMcpMaxConnectAttempts,
    MigrateMcpMediaConfig, MigrateMcpOauthClientConfig, MigrateMcpRetryAndToolTimeout,
    MigrateMcpTrustLevels, MigrateMemoryConsentGateConfig, MigrateMemoryContextLayout,
    MigrateMemoryGraph, MigrateMemoryGraphRecallIncludeImported, MigrateMemoryHebbian,
    MigrateMemoryHebbianConsolidation, MigrateMemoryHebbianSpread, MigrateMemoryPersonaConfig,
    MigrateMemoryReasoning, MigrateMemoryReasoningJudge, MigrateMemoryRetrieval,
    MigrateMemoryRetrievalQueryBias, MigrateMemoryStoreConfig, MigrateMemoryStoreMaxNamespaceRows,
    MigrateMemoryTypeAwareCompose, MigrateMicrocompactConfig, MigrateNliConfig,
    MigrateOrchestrationAssetSensitivity, MigrateOrchestrationCommandConfig,
    MigrateOrchestrationEnsemble, MigrateOrchestrationIdleTimeout, MigrateOrchestrationPersistence,
    MigrateOrchestrationWholePlanVerifierTimeout, MigrateOrchestratorProvider, MigrateOtelFilter,
    MigrateOverflowMaxPerCallOverride, MigratePiiFilterNames, MigratePiiNerMaxBytes,
    MigratePiiWizardOptOut, MigratePlannerMaxTokensDefault, MigratePlannerModelToProvider,
    MigratePluginsReputationConfig, MigratePolicyProviderAndUtilityWindow,
    MigrateProviderMaxConcurrent, MigrateQdrantApiKey, MigrateQdrantTimeoutSecs,
    MigrateQualityConfig, MigrateRateLimitAdvisory, MigrateRetiredClaudeSonnetModel,
    MigrateSandboxConfig, MigrateSandboxEgressFilter, MigrateSchedulerDaemon, MigrateSearchConfig,
    MigrateSecretMaskingConfig, MigrateSecurityProviderRefs, MigrateServeConfig,
    MigrateSessionPersistProviderOverrides, MigrateSessionPersistenceConfig,
    MigrateSessionProviderPersistence, MigrateSessionRecapConfig, MigrateSessionResumeConfig,
    MigrateShadowSentinelConfig, MigrateShellCheckpointsConfig, MigrateShellRiskChainWindowTurns,
    MigrateShellTransactional, MigrateSkillStateConfig, MigrateSkillTrustRequireCheck,
    MigrateSkillsRegistry, MigrateSttToProvider, MigrateSupervisorConfig,
    MigrateTelegramAllowedUserIds, MigrateTelegramExpandableBlockquoteConfig,
    MigrateTelemetryConfig, MigrateToolsCompressionConfig, MigrateTraceMetadata,
    MigrateTrajectoryInheritanceFactor, MigrateTrajectoryToolPairs, MigrateTuiDelights,
    MigrateTuiMouse, MigrateTuiPanelSizing, MigrateTuiThemeConfig, MigrateTuiThemeDefaults,
    MigrateUnattendedConfirmation, MigrateUtilityHighGainTools, MigrateVigilConfig,
    MigrateWorktreeConfig, MigrateWorktreeGitTimeout, MigrateWorktreeQuotaFields,
};

/// Ordered registry of all sequential migration steps.
///
/// Each entry wraps the corresponding free function and is evaluated lazily at first access.
/// The ordering is chronological; the dispatch loop in `src/commands/migrate.rs` iterates
/// this registry rather than calling free functions individually.
///
/// # Examples
///
/// ```rust
/// use zeph_config::migrate::MIGRATIONS;
///
/// // Every step in the registry has a non-empty name.
/// for m in MIGRATIONS.iter() {
///     assert!(!m.name().is_empty());
/// }
/// ```
pub static MIGRATIONS: std::sync::LazyLock<Vec<Box<dyn Migration + Send + Sync>>> =
    std::sync::LazyLock::new(|| {
        vec![
            // Steps 1–25 (pre-existing migrations)
            Box::new(MigrateSttToProvider) as Box<dyn Migration + Send + Sync>,
            Box::new(MigratePlannerModelToProvider),
            Box::new(MigrateMcpTrustLevels),
            Box::new(MigrateAgentRetryToToolsRetry),
            Box::new(MigrateDatabaseUrl),
            Box::new(MigrateShellTransactional),
            Box::new(MigrateAgentBudgetHint),
            Box::new(MigrateForgettingConfig),
            Box::new(MigrateCompressionPredictorConfig),
            Box::new(MigrateMicrocompactConfig),
            Box::new(MigrateAutodreamConfig),
            Box::new(MigrateMagicDocsConfig),
            Box::new(MigrateTelemetryConfig),
            Box::new(MigrateSupervisorConfig),
            Box::new(MigrateOtelFilter),
            Box::new(MigrateEgressConfig),
            Box::new(MigrateVigilConfig),
            Box::new(MigrateSandboxConfig),
            Box::new(MigrateSandboxEgressFilter),
            Box::new(MigrateOrchestrationPersistence),
            Box::new(MigrateSessionRecapConfig),
            Box::new(MigrateMcpElicitationConfig),
            Box::new(MigrateQualityConfig),
            Box::new(MigrateAcpSubagentsConfig),
            Box::new(MigrateHooksPermissionDeniedConfig),
            // Steps 26–35 (most recent migrations, pre-stable-defaults)
            Box::new(MigrateMemoryGraph),
            Box::new(MigrateSchedulerDaemon),
            Box::new(MigrateMemoryRetrieval),
            Box::new(MigrateMemoryReasoning),
            Box::new(MigrateMemoryReasoningJudge),
            Box::new(MigrateMemoryHebbian),
            Box::new(MigrateMemoryHebbianConsolidation),
            Box::new(MigrateMemoryHebbianSpread),
            Box::new(MigrateHooksTurnComplete),
            Box::new(MigrateFocusAutoConsolidateMinWindow),
            // Steps 36–38 (stable-defaults: flip verified-stable config keys to on)
            Box::new(MigrateSessionProviderPersistence),
            Box::new(MigrateMemoryRetrievalQueryBias),
            Box::new(MigrateMemoryPersonaConfig),
            // Step 39 — optional Qdrant API key (#3543)
            Box::new(MigrateQdrantApiKey),
            // Step 40 — MCP startup auto-retry max_connect_attempts (#3568)
            Box::new(MigrateMcpMaxConnectAttempts),
            // Steps 41–42 — goal lifecycle and TACO compression (#3567, #3306)
            Box::new(MigrateGoalsConfig),
            Box::new(MigrateToolsCompressionConfig),
            // Step 43 — orchestrator_provider for scheduling-tier LLM calls (#3300)
            Box::new(MigrateOrchestratorProvider),
            // Step 44 — max_concurrent per-provider admission control hint (#3299)
            Box::new(MigrateProviderMaxConcurrent),
            // Step 45 — advisory notice for GonkaGate → native Gonka upgrade path (#3613)
            Box::new(MigrateGonkagateToGonka),
            // Step 46 — advisory notice for Cocoon decentralized inference provider (#3671)
            Box::new(MigrateCocoonProviderNotice),
            // Step 47 — telemetry.trace_metadata OTEL resource attributes (#4160)
            Box::new(MigrateTraceMetadata),
            // Step 48 — five-signal SYNAPSE retrieval advisory (#4374)
            Box::new(MigrateFiveSignalConfig),
            // Step 49 — rename embed_provider → embedding_provider (#4480)
            Box::new(MigrateEmbedProviderRename),
            // Step 50 — add mcp startup_retry_backoff_ms and tool_timeout_secs (#4004)
            Box::new(MigrateMcpRetryAndToolTimeout),
            // Step 51 — add embed_timeout_secs and compress_timeout_secs to [memory.fidelity] (#4645, #4651)
            Box::new(MigrateFidelityTimeoutDefaults),
            // Step 52 — add persist_provider_overrides to [session] (#4654)
            Box::new(MigrateSessionPersistProviderOverrides),
            // Step 53 — add [cocoon] show_balance advisory notice (#4649)
            Box::new(MigrateCocoonShowBalance),
            // Step 54 — add [worktree] section with defaults (#4679)
            Box::new(MigrateWorktreeConfig),
            // Step 55 — add git_timeout_secs to [worktree] (#4704)
            Box::new(MigrateWorktreeGitTimeout),
            // Step 56 — add [llm.stream_limits] commented advisory notice (#4750)
            Box::new(MigrateLlmStreamLimits),
            // Step 57 — add [durable] execution-layer section, default-off (spec-064, #4949)
            Box::new(MigrateDurableConfig),
            // Step 58 — rename [experiments] eval_model → eval_provider (#4987)
            Box::new(MigrateEvalModelToProvider),
            // Step 59 — add [caveman] ultra-compressed output section (#4985)
            Box::new(MigrateCavemanConfig),
            // Step 60 — add [tools.shell] checkpoints_enabled and max_checkpoints (#4990)
            Box::new(MigrateShellCheckpointsConfig),
            // Step 61 — add [knowledge] section advisory notice (spec-067, #5017)
            Box::new(MigrateKnowledgeConfig),
            // Step 62 — add [deep_link] section advisory notice (spec-066, #5011)
            Box::new(MigrateDeepLinkConfig),
            // Step 63 — add recall_include_imported to [memory.graph] (#5015)
            Box::new(MigrateMemoryGraphRecallIncludeImported),
            // Step 64 — add policy_provider and utility_window advisory comments (#5067)
            Box::new(MigratePolicyProviderAndUtilityWindow),
            // Step 65 — add [tui.theme] advisory block (Theme System 2.0, #5087)
            Box::new(MigrateTuiThemeConfig),
            // Step 66 — insert active name/color_mode defaults into [tui.theme] (#5091)
            Box::new(MigrateTuiThemeDefaults),
            // Step 67 — add [tui.delights] advisory block (#5104)
            Box::new(MigrateTuiDelights),
            // Step 68 — add mouse = false advisory comment under [tui] (#5103)
            Box::new(MigrateTuiMouse),
            // Step 69 — add default_asset_sensitivity advisory comment under [orchestration] (spec-068, #3934)
            Box::new(MigrateOrchestrationAssetSensitivity),
            // Step 70 — add session-persistence keys + [session.condense] advisory block (#5343)
            Box::new(MigrateSessionPersistenceConfig),
            // Step 71 — add [serve] advisory block for `zeph serve` (spec-068 §9, #5343)
            Box::new(MigrateServeConfig),
            // Step 72 — add [security.content_isolation.nli] advisory block (#5438)
            Box::new(MigrateNliConfig),
            // Step 73 — add [security.content_isolation.secret_masking] advisory block (#5437)
            Box::new(MigrateSecretMaskingConfig),
            // Step 74 — add a commented `filter_names = false` advisory to an existing
            // [security.pii_filter] table (#5530)
            Box::new(MigratePiiFilterNames),
            // Step 75 — add qdrant_timeout_secs advisory under [memory]
            Box::new(MigrateQdrantTimeoutSecs),
            // Step 76 — add high_gain_tools advisory under [tools.utility] (#5659)
            Box::new(MigrateUtilityHighGainTools),
            // Step 77 — add [[acp.auth_clients]] advisory block (#5868)
            Box::new(MigrateAcpAuthClientsConfig),
            // Step 78 — add [skills.registry] advisory block (spec-045, #5869)
            Box::new(MigrateSkillsRegistry),
            // Step 79 — add shared_db = false advisory to an existing active [durable] table (#5996)
            Box::new(MigrateDurableSharedDb),
            // Step 80 — add require_integrity_check_on_promote advisory to an existing active
            // [skills.trust] table (#6087)
            Box::new(MigrateSkillTrustRequireCheck),
            // Step 81 — add [security.shadow_sentinel] advisory block (spec 050, #5934)
            Box::new(MigrateShadowSentinelConfig),
            // Step 82 — add [a2a_client] card_trust_policy/trusted_agent_keys advisory block (#5928)
            Box::new(MigrateA2aCardTrustConfig),
            // Step 83 — add max_worktrees/disk_quota_mb/auto_reconcile_secs/
            // reconcile_on_startup advisory comments to an existing active [worktree]
            // table (#5924)
            Box::new(MigrateWorktreeQuotaFields),
            // Step 84 — drop the inert require_tls/ssrf_protection keys from an existing
            // active [a2a] table (#5885)
            Box::new(MigrateA2aServerRemoveInertFields),
            // Step 85 — add [memory.type_aware_compose] advisory block for MemGuard
            // type-aware retrieval composition (spec 004-16, #6086)
            Box::new(MigrateMemoryTypeAwareCompose),
            // Step 86 — add [orchestration.ensemble] advisory block for ORCH-style
            // deterministic verifier ensemble-merge (spec 073, #6232)
            Box::new(MigrateOrchestrationEnsemble),
            // Step 87 — add stale_running_after_secs advisory to an existing active
            // [durable.retention] table for the crash-orphan sweep (spec-064, #6254)
            Box::new(MigrateDurableStaleRunningAfterSecs),
            // Step 88 — add default_idle_timeout_secs advisory comment under [orchestration]
            // (spec-075-orchestration-node-control-parity, #6021)
            Box::new(MigrateOrchestrationIdleTimeout),
            // Step 89 — add media_passthrough = false to existing [[mcp.servers]] entries and
            // a commented [mcp.media] advisory block (spec-072, #6241)
            Box::new(MigrateMcpMediaConfig),
            // Step 90 — add max_per_call_override advisory comment under [tools.overflow]
            // (#3079)
            Box::new(MigrateOverflowMaxPerCallOverride),
            // Step 91 — add [orchestration.command] advisory block for Command-style
            // dynamic task handoff (spec-080, #6363)
            Box::new(MigrateOrchestrationCommandConfig),
            // Step 92 — add [memory.store] advisory block for the generic cross-thread
            // key-value store (spec-080, #6363)
            Box::new(MigrateMemoryStoreConfig),
            // Step 93 — add whole_plan_verifier_timeout_secs advisory comment under
            // [orchestration] (#6379)
            Box::new(MigrateOrchestrationWholePlanVerifierTimeout),
            // Step 94 — add [session.resume] advisory block for the resume-visibility
            // banner and /history bound (spec-068 §13, §18, #6420)
            Box::new(MigrateSessionResumeConfig),
            // Step 95 — add time_reminder_enabled/time_reminder_interval_requests advisory
            // comments under [agent] (#6361)
            Box::new(MigrateAgentTimeReminder),
            // Step 96 — add [tools.search] advisory block for the native query-based
            // web_search tool (spec 006-1-web-search, #6358)
            Box::new(MigrateSearchConfig),
            // Step 97 — insert active key_id = 0 into an existing [durable] table lacking it
            // (AEAD payload-key rotation, #6447)
            Box::new(MigrateDurableKeyRotation),
            // Step 98 — add [plugins.reputation] advisory block for the install-time
            // name-similarity/typosquat check (spec-043, #5864)
            Box::new(MigratePluginsReputationConfig),
            // Step 99 — add a documentation-only advisory comment to an existing active
            // [durable] table noting that row-HMAC + high-water-mark tamper-evidence
            // (issue #6360) is unconditional, not a new opt-in toggle
            Box::new(MigrateDurableHwmAdvisory),
            // Step 100 — add [integrity] advisory block for vault-anchor downgrade-resistance
            // (issue #6449)
            Box::new(MigrateIntegrityConfig),
            // Step 101 — advisory notice for [security.rate_limit] default-on posture (#6469)
            Box::new(MigrateRateLimitAdvisory),
            // Step 102 — insert active delegation_mode = "proactive" into an existing
            // [agents] table with enabled = true and no delegation_mode key (#5857)
            Box::new(MigrateAgentsDelegationMode),
            // Step 103 — add [memory.consent_gate] advisory block for the write-time
            // memory-consent gate (issue #6490, MemGhost)
            Box::new(MigrateMemoryConsentGateConfig),
            // Step 104 — add expandable_blockquote_min_lines advisory comment to an
            // existing active [telegram] table (spec 007-3-telegram-rich-text, #6541)
            Box::new(MigrateTelegramExpandableBlockquoteConfig),
            // Step 105 — insert active max_spawns_per_session = 100 into an existing
            // [agents] table with enabled = true and no max_spawns_per_session key (#6545)
            Box::new(MigrateAgentsMaxSpawnsPerSession),
            // Step 106 — add risk_chain_window_turns advisory comment to [tools.shell]
            // for RiskChainAccumulator's cross-turn multi-step chain detection (#6603)
            Box::new(MigrateShellRiskChainWindowTurns),
            // Step 107 — add panel_sizing = "auto" advisory comment under [tui] (#6675)
            Box::new(MigrateTuiPanelSizing),
            // Step 108 — add [agents.peer_messaging] advisory block for live inter-sub-agent
            // messaging (spec 087-subagent-peer-messaging, #5871)
            Box::new(MigrateAgentsPeerMessagingConfig),
            // Step 109 — insert active max_namespace_rows = 256 into an existing active
            // [memory.store] table that lacks it (#6774)
            Box::new(MigrateMemoryStoreMaxNamespaceRows),
            // Step 110 — add a server_compaction_trigger_tokens hint to Claude provider
            // entries with server_compaction = true (#6825)
            Box::new(MigrateClaudeCompactionTrigger),
            // Step 111 — add a [memory] context_layout advisory block (spec 088, #6846)
            Box::new(MigrateMemoryContextLayout),
            // Step 112 — add an advisory [skills.state] block (spec 086, #6766)
            Box::new(MigrateSkillStateConfig),
            // Step 113 — add an advisory correction_confidence_calibration line under
            // [skills.learning] (spec 054, #6880)
            Box::new(MigrateCorrectionConfidenceCalibration),
            // Step 114 — add an advisory auto_check line under [goals] (spec 089, #6881)
            Box::new(MigrateGoalsAutoCheck),
            // Step 115 — add advisory allowed_user_ids / allowed_bot_ids lines under [telegram]
            // (spec 007-channels, #7036)
            Box::new(MigrateTelegramAllowedUserIds),
            // Step 116 — add an advisory speed hint to Claude [[llm.providers]] entries
            // (spec 003-llm-providers, #7032)
            Box::new(MigrateClaudeSpeed),
            // Step 117 — add a commented [acp.ide_mcp] grants and cap block (#7081, #7082)
            Box::new(MigrateAcpIdeMcpConfig),
            // Step 118 — add advisory [tools.ask_user] and [llm.cache_keepalive] blocks
            // (specs 090 / 091)
            Box::new(MigrateInteractionConfig),
            // Step 119 — rewrite the retired claude-sonnet-4-5-20250929 model id (#7094)
            Box::new(MigrateRetiredClaudeSonnetModel),
            // Step 120 — add an advisory [agents] instructions line (#7157)
            Box::new(MigrateAgentsInstructions),
            // Step 121 — rewrite the guardrail, quarantine and NLI provider keys to entry names
            // (#7270); causal IPI added by #7301
            Box::new(MigrateSecurityProviderRefs),
            // Step 122 — advertise [mcp.servers.oauth.client] (#6914)
            Box::new(MigrateMcpOauthClientConfig),
            // Step 123 — rewrite [acp] available_models prefixes to entry names (#7309)
            Box::new(MigrateAcpModelKeys),
            // Step 124 — comment out the former planner_max_tokens default (#7306)
            Box::new(MigratePlannerMaxTokensDefault),
            // Step 125 — advertise [[security.trajectory.tool_pairs]] (#7390)
            Box::new(MigrateTrajectoryToolPairs),
            // Step 126 — advertise [security] unattended_confirmation
            Box::new(MigrateUnattendedConfirmation),
            // Step 127 — remove the dead [security.trajectory] subagent_inheritance_factor
            Box::new(MigrateTrajectoryInheritanceFactor),
            // Step 128 — remove the wizard-written pii_enabled = false (#7516).
            // Must stay before the rename below, which removes the key this step looks for.
            Box::new(MigratePiiWizardOptOut),
            // Step 129 — rename [classifiers] pii_ner_max_chars to pii_ner_max_bytes (#7053)
            Box::new(MigratePiiNerMaxBytes),
            // Step 130 — advertise [acp] network_auto_approve (#7619)
            Box::new(MigrateAcpNetworkAutoApprove),
        ]
    });

// Helper to create a formatted value (used in tests).
#[cfg(test)]
fn make_formatted_str(s: &str) -> Value {
    use toml_edit::Formatted;
    Value::String(Formatted::new(s.to_owned()))
}

#[cfg(test)]
mod tests;
