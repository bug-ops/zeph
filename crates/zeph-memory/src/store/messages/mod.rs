// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use futures::TryStreamExt as _;
use zeph_common;
use zeph_common::ContextFidelity;
use zeph_db::ActiveDialect;
use zeph_db::fts::sanitize_fts_query;
use zeph_db::{begin_write, placeholder_list, sql};
use zeph_llm::provider::{Message, MessageMetadata, MessagePart, MessageVisibility, Role};

use super::SqliteStore;
use crate::error::MemoryError;
use crate::types::{ConversationId, MessageId};

/// Maximum number of `id IN (...)` placeholders (rows) per batched query chunk.
///
/// Stays under `SQLite`'s `SQLITE_MAX_VARIABLE_NUMBER = 999` bind-parameter limit even
/// for the two-bind-per-row queries in this module (`490 * 2 = 980 < 999`).
const MAX_BATCH: usize = 490;

/// SQL fragment binding a `?` placeholder into `compacted_at` (`TEXT` on `SQLite`,
/// `TIMESTAMPTZ` on `PostgreSQL`), dialect-selected.
///
/// `compacted_at` is written as a Rust-formatted epoch-seconds string, which has no
/// valid `timestamptz` input syntax on Postgres — see
/// [`zeph_db::dialect::Dialect::timestamptz_from_epoch`] for why a bare bind (or one
/// under `TIMESTAMPTZ_CAST`) is insufficient there.
fn compacted_at_bind_expr() -> String {
    <ActiveDialect as zeph_db::dialect::Dialect>::timestamptz_from_epoch("?")
}

/// `column NOT IN (...)` predicate excluding every [`MessageVisibility`] variant for which
/// `visible` is false, so new variants are classified by the type, not by a hand-written list.
fn visibility_filter_sql(column: &str, visible: impl Fn(MessageVisibility) -> bool) -> String {
    let hidden: Vec<String> = MessageVisibility::ALL
        .into_iter()
        .filter(|v| !visible(*v))
        .map(|v| format!("'{}'", v.as_db_str()))
        .collect();
    if hidden.is_empty() {
        "1 = 1".to_owned()
    } else {
        format!("{column} NOT IN ({})", hidden.join(", "))
    }
}

fn agent_visible_sql(column: &str) -> String {
    visibility_filter_sql(column, MessageVisibility::is_agent_visible)
}

fn user_visible_sql(column: &str) -> String {
    visibility_filter_sql(column, MessageVisibility::is_user_visible)
}

fn parse_role(s: &str) -> Role {
    match s {
        "assistant" => Role::Assistant,
        "system" => Role::System,
        _ => Role::User,
    }
}

/// Row shape shared by `load_history` and `load_history_filtered`: `(role, content, parts_json,
/// visibility, id, fidelity_tag, trust_level)`. Factored out to satisfy
/// `clippy::type_complexity` — the two call sites are otherwise identical `SELECT`s over the
/// same columns.
type HistoryRow = (String, String, String, String, i64, i32, Option<String>);

/// Parse the persisted `trust_level` column (issue #6490's provenance string, written by
/// [`SqliteStore::save_message_with_provenance`]) into the raw `u8` ordinal
/// [`MessageMetadata::trust_level`] expects, restoring the write-time memory-consent gate's
/// context tag across a session reload (issue #6558 — closes the residual "process
/// restart/reattach" TOCTOU window the in-memory-only tag alone cannot cover).
///
/// Mirrors `zeph_sanitizer::ContentTrustLevel::from_str_opt`'s string mapping without
/// depending on `zeph-sanitizer` (see [`SqliteStore::save_message_with_provenance`]'s doc
/// comment — the dependency would cycle). `NULL` (legacy rows written before #6544, or writers that
/// never set provenance) means "not recorded" and must stay `None` — never silently promoted
/// to `Trusted`, since `Agent::context_max_trust_level`'s `filter_map` already skips `None`
/// entirely rather than treating it as a trusted `Some(0)`. Any other, unrecognized non-`NULL`
/// value (schema drift, manual tampering) is treated as the most conservative tier rather than
/// discarded, matching `zeph_core::memory_tools::parse_consent_trust_level`'s fail-safe
/// convention.
fn parse_persisted_trust_level(s: Option<&str>) -> Option<u8> {
    match s {
        None => None,
        Some("trusted") => Some(0),
        Some("local_untrusted") => Some(1),
        Some("external_untrusted") => Some(2),
        Some(other) => {
            tracing::warn!(
                value = other,
                "unrecognized persisted trust_level, treating as external_untrusted"
            );
            Some(2)
        }
    }
}

/// Inverse of [`parse_persisted_trust_level`]: encode a raw `u8` ordinal (as carried by
/// `MessageMetadata::trust_level`) into the `trust_level` column's string form for INSERT
/// binds. `None` persists as `NULL` ("provenance not recorded" — see
/// [`SqliteStore::save_message_with_provenance`]'s doc comment). Any ordinal `>= 2` maps to
/// `"external_untrusted"` (the most conservative tier) rather than panicking or silently
/// dropping — defensive against a future `ContentTrustLevel` variant this crate does not know
/// about, matching `zeph_sanitizer::TurnContextTrust::from_u8_or_untrusted`'s own clamping behavior.
fn trust_level_ordinal_to_str(ordinal: Option<u8>) -> Option<&'static str> {
    match ordinal {
        None => None,
        Some(0) => Some("trusted"),
        Some(1) => Some("local_untrusted"),
        Some(_) => Some("external_untrusted"),
    }
}

#[must_use]
pub fn role_str(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::Assistant => "assistant",
        Role::User | _ => "user",
    }
}

/// Map a legacy externally-tagged variant key to the `kind` value used by the current
/// internally-tagged schema.
fn legacy_key_to_kind(key: &str) -> Option<&'static str> {
    match key {
        "Text" => Some("text"),
        "ToolOutput" => Some("tool_output"),
        "Recall" => Some("recall"),
        "CodeContext" => Some("code_context"),
        "Summary" => Some("summary"),
        "CrossSession" => Some("cross_session"),
        "ToolUse" => Some("tool_use"),
        "ToolResult" => Some("tool_result"),
        "Image" => Some("image"),
        "ThinkingBlock" => Some("thinking_block"),
        "RedactedThinkingBlock" => Some("redacted_thinking_block"),
        "Compaction" => Some("compaction"),
        _ => None,
    }
}

/// Attempt to parse a JSON string written in the pre-v0.17.1 externally-tagged format.
///
/// Old format: `[{"Summary":{"text":"..."}}, ...]`
/// New format: `[{"kind":"summary","text":"..."}, ...]`
///
/// Returns `None` if the input does not look like the old format or if any element fails
/// to deserialize after conversion.
fn try_parse_legacy_parts(parts_json: &str) -> Option<Vec<MessagePart>> {
    let array: Vec<serde_json::Value> = serde_json::from_str(parts_json).ok()?;
    let mut result = Vec::with_capacity(array.len());
    for element in array {
        let obj = element.as_object()?;
        if obj.contains_key("kind") {
            return None;
        }
        if obj.len() != 1 {
            return None;
        }
        let (key, inner) = obj.iter().next()?;
        let kind = legacy_key_to_kind(key)?;
        let mut new_obj = match inner {
            serde_json::Value::Object(m) => m.clone(),
            // Image variant wraps a single object directly
            other => {
                let mut m = serde_json::Map::new();
                m.insert("data".to_string(), other.clone());
                m
            }
        };
        new_obj.insert(
            "kind".to_string(),
            serde_json::Value::String(kind.to_string()),
        );
        let part: MessagePart = serde_json::from_value(serde_json::Value::Object(new_obj)).ok()?;
        result.push(part);
    }
    Some(result)
}

/// Deserialize message parts from a stored JSON string.
///
/// Returns an empty `Vec` and logs a warning if deserialization fails, including the role and
/// a truncated excerpt of the malformed JSON for diagnostics.
fn parse_parts_json(role_str: &str, parts_json: &str) -> Vec<MessagePart> {
    if parts_json == "[]" {
        return vec![];
    }
    match serde_json::from_str(parts_json) {
        Ok(p) => p,
        Err(e) => {
            if let Some(parts) = try_parse_legacy_parts(parts_json) {
                let truncated = parts_json.chars().take(120).collect::<String>();
                tracing::warn!(
                    role = %role_str,
                    parts_json = %truncated,
                    "loaded legacy-format message parts via compat path"
                );
                return parts;
            }
            let truncated = parts_json.chars().take(120).collect::<String>();
            tracing::warn!(
                role = %role_str,
                parts_json = %truncated,
                error = %e,
                "failed to deserialize message parts, falling back to empty"
            );
            vec![]
        }
    }
}

impl SqliteStore {
    /// Create a new conversation and return its ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub async fn create_conversation(&self) -> Result<ConversationId, MemoryError> {
        let row: (ConversationId,) = zeph_db::query_as(sql!(
            "INSERT INTO conversations DEFAULT VALUES RETURNING id"
        ))
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Save a message to the given conversation and return the message ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub async fn save_message(
        &self,
        conversation_id: ConversationId,
        role: &str,
        content: &str,
    ) -> Result<MessageId, MemoryError> {
        self.save_message_with_parts(conversation_id, role, content, "[]")
            .await
    }

    /// Save a message with structured parts JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub async fn save_message_with_parts(
        &self,
        conversation_id: ConversationId,
        role: &str,
        content: &str,
        parts_json: &str,
    ) -> Result<MessageId, MemoryError> {
        self.save_message_with_metadata(
            conversation_id,
            role,
            content,
            parts_json,
            MessageVisibility::Both,
        )
        .await
    }

    /// Save a message with an optional category tag.
    ///
    /// The `category` column is NULL when `None` — existing rows are unaffected.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub async fn save_message_with_category(
        &self,
        conversation_id: ConversationId,
        role: &str,
        content: &str,
        category: Option<&str>,
    ) -> Result<MessageId, MemoryError> {
        let importance_score = crate::semantic::importance::compute_importance(content, role);
        let row: (MessageId,) = zeph_db::query_as(sql!(
            "INSERT INTO messages \
                 (conversation_id, role, content, parts, visibility, \
                  importance_score, category) \
                 VALUES (?, ?, ?, '[]', 'both', ?, ?) RETURNING id"
        ))
        .bind(conversation_id)
        .bind(role)
        .bind(content)
        .bind(importance_score)
        .bind(category)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Save a message with visibility metadata.
    ///
    /// Thin wrapper over [`Self::save_message_with_provenance`] with `source_kind`/
    /// `trust_level` left `NULL` — use that method directly at call sites that have
    /// provenance information available (issue #6490).
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub async fn save_message_with_metadata(
        &self,
        conversation_id: ConversationId,
        role: &str,
        content: &str,
        parts_json: &str,
        visibility: MessageVisibility,
    ) -> Result<MessageId, MemoryError> {
        self.save_message_with_provenance(
            conversation_id,
            role,
            content,
            parts_json,
            visibility,
            None,
            None,
        )
        .await
    }

    /// Save a message with visibility metadata and write-time provenance tagging (issue #6490).
    ///
    /// `source_kind`/`trust_level` should be the `as_str()` output of
    /// `zeph_sanitizer::ContentSourceKind`/`ContentTrustLevel`. `zeph-memory` stores them as
    /// opaque strings rather than depending on `zeph-sanitizer` directly — that crate already
    /// depends on `zeph-memory`, so the reverse edge would create a cycle. `None` leaves the
    /// column `NULL`, meaning "provenance not recorded" (legacy rows, or writers that have not
    /// been updated yet); it is never used to mean "trusted".
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "save_message_with_provenance This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
    )]
    pub async fn save_message_with_provenance(
        &self,
        conversation_id: ConversationId,
        role: &str,
        content: &str,
        parts_json: &str,
        visibility: MessageVisibility,
        source_kind: Option<&str>,
        trust_level: Option<&str>,
    ) -> Result<MessageId, MemoryError> {
        const MAX_BYTES: zeph_common::text::ByteLimit =
            zeph_common::text::ByteLimit::new(100 * 1024);

        // Truncate plain-text content only. `parts_json` is skipped because a
        // mid-byte cut produces invalid JSON that breaks downstream deserialization.
        let content_cow: std::borrow::Cow<'_, str> = if content.len() > MAX_BYTES.get() {
            tracing::debug!(
                original_bytes = content.len(),
                "save_message: content exceeds 100KB, truncating"
            );
            std::borrow::Cow::Owned(format!(
                "{}... [truncated, {} bytes total]",
                zeph_common::text::truncate_to_bytes_ref(content, MAX_BYTES),
                content.len()
            ))
        } else {
            std::borrow::Cow::Borrowed(content)
        };

        let importance_score = crate::semantic::importance::compute_importance(&content_cow, role);
        let json_cast = <ActiveDialect as zeph_db::dialect::Dialect>::JSON_CAST;
        let insert_sql = zeph_db::rewrite_placeholders(&format!(
            "INSERT INTO messages \
             (conversation_id, role, content, parts, visibility, importance_score, \
              source_kind, trust_level) \
             VALUES (?, ?, ?, ?{json_cast}, ?, ?, ?, ?) RETURNING id"
        ));
        let row: (MessageId,) = zeph_db::query_as(sqlx::AssertSqlSafe(insert_sql))
            .bind(conversation_id)
            .bind(role)
            .bind(content_cow.as_ref())
            .bind(parts_json)
            .bind(visibility.as_db_str())
            .bind(importance_score)
            .bind(source_kind)
            .bind(trust_level)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.0)
    }

    /// Load the most recent messages for a conversation, up to `limit`.
    ///
    /// Restores persisted `fidelity_tag` into [`MessageMetadata::fidelity_tag`].
    /// A stored value of `0` maps to `None` (never scored / Full by default) so
    /// messages written before CAM was enabled do not acquire a spurious floor.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn load_history(
        &self,
        conversation_id: ConversationId,
        limit: u32,
    ) -> Result<Vec<Message>, MemoryError> {
        let parts_select = <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("parts");
        let raw = format!(
            "SELECT role, content, {parts_select} AS parts, visibility, id, \
                    CAST(fidelity_tag AS INTEGER) AS fidelity_tag, trust_level FROM (\
                SELECT role, content, parts, visibility, id, fidelity_tag, trust_level \
                FROM messages \
                WHERE conversation_id = ? AND deleted_at IS NULL \
                ORDER BY id DESC \
                LIMIT ?\
             ) ORDER BY id ASC"
        );
        let sql = zeph_db::rewrite_placeholders(&raw);
        let rows: Vec<HistoryRow> = zeph_db::query_as(sqlx::AssertSqlSafe(sql))
            .bind(conversation_id)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;

        let messages = rows
            .into_iter()
            .map(
                |(
                    role_str,
                    content,
                    parts_json,
                    visibility_str,
                    row_id,
                    fidelity_raw,
                    trust_level_str,
                )| {
                    let parts = parse_parts_json(&role_str, &parts_json);
                    Message {
                        role: parse_role(&role_str),
                        content,
                        parts,
                        metadata: MessageMetadata {
                            visibility: MessageVisibility::from_db_str(&visibility_str),
                            compacted_at: None,
                            deferred_summary: None,
                            focus_pinned: false,
                            focus_marker_id: None,
                            db_id: Some(row_id),
                            fidelity_tag: if fidelity_raw == 0 {
                                None
                            } else {
                                u8::try_from(fidelity_raw)
                                    .ok()
                                    .map(ContextFidelity::from_u8)
                            },
                            embedding: None,
                            trust_level: parse_persisted_trust_level(trust_level_str.as_deref()),
                            origin: None,
                            subgoal_id: None,
                            request_policy: None,
                        },
                    }
                },
            )
            .collect();
        Ok(messages)
    }

    /// Load messages filtered by visibility flags.
    ///
    /// Pass `Some(true)` to filter by a flag, `None` to skip filtering.
    ///
    /// Restores persisted `fidelity_tag` into [`MessageMetadata::fidelity_tag`].
    /// A stored value of `0` maps to `None` (never scored / Full by default) so
    /// messages written before CAM was enabled do not acquire a spurious floor.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn load_history_filtered(
        &self,
        conversation_id: ConversationId,
        limit: u32,
        agent_visible: Option<bool>,
        user_visible: Option<bool>,
    ) -> Result<Vec<Message>, MemoryError> {
        let agent_filter = if agent_visible == Some(true) {
            agent_visible_sql("visibility")
        } else {
            "1 = 1".to_owned()
        };
        let user_filter = if user_visible == Some(true) {
            user_visible_sql("visibility")
        } else {
            "1 = 1".to_owned()
        };

        let parts_select = <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("parts");
        let raw = format!(
            "WITH recent AS (\
                SELECT role, content, parts, visibility, id, fidelity_tag, trust_level \
                FROM messages \
                WHERE conversation_id = ? \
                  AND deleted_at IS NULL \
                  AND {agent_filter} \
                  AND {user_filter} \
                ORDER BY id DESC \
                LIMIT ?\
             ) SELECT role, content, {parts_select} AS parts, visibility, id, \
                      CAST(fidelity_tag AS INTEGER) AS fidelity_tag, trust_level \
                      FROM recent ORDER BY id ASC"
        );
        let sql = zeph_db::rewrite_placeholders(&raw);
        let rows: Vec<HistoryRow> = zeph_db::query_as(sqlx::AssertSqlSafe(sql))
            .bind(conversation_id)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;

        let messages = rows
            .into_iter()
            .map(
                |(
                    role_str,
                    content,
                    parts_json,
                    visibility_str,
                    row_id,
                    fidelity_raw,
                    trust_level_str,
                )| {
                    let parts = parse_parts_json(&role_str, &parts_json);
                    Message {
                        role: parse_role(&role_str),
                        content,
                        parts,
                        metadata: MessageMetadata {
                            visibility: MessageVisibility::from_db_str(&visibility_str),
                            compacted_at: None,
                            deferred_summary: None,
                            focus_pinned: false,
                            focus_marker_id: None,
                            db_id: Some(row_id),
                            fidelity_tag: if fidelity_raw == 0 {
                                None
                            } else {
                                u8::try_from(fidelity_raw)
                                    .ok()
                                    .map(ContextFidelity::from_u8)
                            },
                            embedding: None,
                            trust_level: parse_persisted_trust_level(trust_level_str.as_deref()),
                            origin: None,
                            subgoal_id: None,
                            request_policy: None,
                        },
                    }
                },
            )
            .collect();
        Ok(messages)
    }

    /// Batch-update fidelity tags for messages by their database IDs.
    ///
    /// Called after fidelity scoring to persist the assigned fidelity levels so subsequent
    /// turns see the persisted floor invariant.
    ///
    /// Updates are chunked at 333 rows per statement to stay under `SQLITE_MAX_VARIABLE_NUMBER=999`
    /// (each row uses 3 bind slots). All chunks execute in a single transaction for atomicity.
    /// The operation is a no-op when `updates` is empty.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction or any UPDATE fails.
    pub async fn update_fidelity_tags(
        &self,
        updates: &[(MessageId, u8)],
    ) -> Result<(), MemoryError> {
        // Each row occupies 3 SQLite bind slots (2 for CASE arm + 1 for IN list).
        // SQLITE_MAX_VARIABLE_NUMBER = 999, so max rows per statement = floor(999/3) = 333.
        const MAX_FIDELITY_BATCH: usize = 333;
        if updates.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for chunk in updates.chunks(MAX_FIDELITY_BATCH) {
            let case_arms: String = chunk
                .iter()
                .map(|_| "WHEN ? THEN ?")
                .collect::<Vec<_>>()
                .join(" ");
            let in_list: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let sql = zeph_db::rewrite_placeholders(&format!(
                "UPDATE messages SET fidelity_tag = CASE id {case_arms} END WHERE id IN ({in_list})"
            ));
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(sql));
            for &(id, tag) in chunk {
                q = q.bind(id.0).bind(i32::from(tag));
            }
            for &(id, _) in chunk {
                q = q.bind(id.0);
            }
            q.execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Atomically mark a range of messages as user-only and insert a summary as agent-only.
    ///
    /// Within a single transaction:
    /// 1. Updates `visibility=user_only, compacted_at=now` for messages in `compacted_range`.
    /// 2. Inserts `summary_content` with `visibility=agent_only`.
    ///
    /// Returns the `MessageId` of the inserted summary.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction fails.
    /// `trust_level` is the worst-case `MessageMetadata::trust_level` across the compacted-away
    /// messages (issue #6558 follow-up, S3) — persisted on the summary row so the memory-consent
    /// gate's context tag survives a session reload, matching provenance rows written by
    /// [`Self::save_message_with_provenance`]. `None` when no compacted message was tagged.
    pub async fn replace_conversation(
        &self,
        conversation_id: ConversationId,
        compacted_range: std::ops::RangeInclusive<MessageId>,
        summary_role: &str,
        summary_content: &str,
        trust_level: Option<u8>,
    ) -> Result<MessageId, MemoryError> {
        let now = {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            format!("{secs}")
        };
        let start_id = compacted_range.start().0;
        let end_id = compacted_range.end().0;

        let mut tx = self.pool.begin().await?;

        let compacted_at_expr = compacted_at_bind_expr();
        let update_sql = zeph_db::rewrite_placeholders(&format!(
            "UPDATE messages SET visibility = 'user_only', compacted_at = {compacted_at_expr} \
             WHERE conversation_id = ? AND id >= ? AND id <= ?"
        ));
        zeph_db::query(sqlx::AssertSqlSafe(update_sql))
            .bind(&now)
            .bind(conversation_id)
            .bind(start_id)
            .bind(end_id)
            .execute(&mut *tx)
            .await?;

        // importance_score uses schema DEFAULT 0.5 (neutral); compaction summaries are not scored at write time.
        let row: (MessageId,) = zeph_db::query_as(sql!(
            "INSERT INTO messages \
             (conversation_id, role, content, parts, visibility, trust_level) \
             VALUES (?, ?, ?, '[]', 'agent_only', ?) RETURNING id"
        ))
        .bind(conversation_id)
        .bind(summary_role)
        .bind(summary_content)
        .bind(trust_level_ordinal_to_str(trust_level))
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(row.0)
    }

    /// Atomically hide `tool_use/tool_result` message pairs and insert summary messages.
    ///
    /// Within a single transaction:
    /// 1. Sets `visibility=user_only, compacted_at=<now>` for each ID in `hide_ids`.
    /// 2. Inserts each text in `summaries` as a new agent-only assistant message.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction fails.
    /// `trust_levels[i]` is the worst-case `MessageMetadata::trust_level` of the tool pair
    /// `summaries[i]` replaces (issue #6558 follow-up, S3) — persisted on each summary row so
    /// the memory-consent gate's context tag survives a session reload. A missing or `None`
    /// entry (index out of range, or explicit `None`) persists as `NULL`, matching an
    /// untagged/trusted pair.
    pub async fn apply_tool_pair_summaries(
        &self,
        conversation_id: ConversationId,
        hide_ids: &[i64],
        summaries: &[String],
        trust_levels: &[Option<u8>],
    ) -> Result<(), MemoryError> {
        if hide_ids.is_empty() && summaries.is_empty() {
            return Ok(());
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();

        let mut tx = self.pool.begin().await?;

        let compacted_at_expr = compacted_at_bind_expr();
        for chunk in hide_ids.chunks(MAX_BATCH) {
            let in_list: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let update_sql = zeph_db::rewrite_placeholders(&format!(
                "UPDATE messages SET visibility = 'user_only', compacted_at = {compacted_at_expr} \
                 WHERE id IN ({in_list})"
            ));
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(update_sql)).bind(&now);
            for &id in chunk {
                q = q.bind(id);
            }
            q.execute(&mut *tx).await?;
        }

        for (i, summary) in summaries.iter().enumerate() {
            let content = format!("[tool summary] {summary}");
            let parts = serde_json::to_string(&[MessagePart::Summary {
                text: summary.clone(),
            }])
            .unwrap_or_else(|_| "[]".to_string());
            let trust_level = trust_levels.get(i).copied().flatten();
            let json_cast = <ActiveDialect as zeph_db::dialect::Dialect>::JSON_CAST;
            let insert_sql = zeph_db::rewrite_placeholders(&format!(
                "INSERT INTO messages \
                 (conversation_id, role, content, parts, visibility, trust_level) \
                 VALUES (?, 'assistant', ?, ?{json_cast}, 'agent_only', ?)"
            ));
            zeph_db::query(sqlx::AssertSqlSafe(insert_sql))
                .bind(conversation_id)
                .bind(&content)
                .bind(&parts)
                .bind(trust_level_ordinal_to_str(trust_level))
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    /// Return the IDs of the N oldest messages in a conversation (ascending order).
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn oldest_message_ids(
        &self,
        conversation_id: ConversationId,
        n: u32,
    ) -> Result<Vec<MessageId>, MemoryError> {
        let rows: Vec<(MessageId,)> = zeph_db::query_as(
            sql!("SELECT id FROM messages WHERE conversation_id = ? AND deleted_at IS NULL ORDER BY id ASC LIMIT ?"),
        )
        .bind(conversation_id)
        .bind(i64::from(n))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    /// Return the ID of the most recent conversation, if any.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn latest_conversation_id(&self) -> Result<Option<ConversationId>, MemoryError> {
        let row: Option<(ConversationId,)> = zeph_db::query_as(sql!(
            "SELECT id FROM conversations ORDER BY id DESC LIMIT 1"
        ))
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.0))
    }

    /// Fetch a single message by its ID.
    ///
    /// Restores persisted `fidelity_tag` into [`MessageMetadata::fidelity_tag`].
    /// A stored value of `0` maps to `None` (never scored / Full by default) so
    /// messages written before CAM was enabled do not acquire a spurious floor.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn message_by_id(
        &self,
        message_id: MessageId,
    ) -> Result<Option<Message>, MemoryError> {
        let parts_select = <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("parts");
        let sql = zeph_db::rewrite_placeholders(&format!(
            "SELECT role, content, {parts_select} AS parts, visibility, \
                    CAST(fidelity_tag AS INTEGER) AS fidelity_tag, trust_level FROM messages \
             WHERE id = ? AND deleted_at IS NULL"
        ));
        let row: Option<(String, String, String, String, i32, Option<String>)> =
            zeph_db::query_as(sqlx::AssertSqlSafe(sql))
                .bind(message_id)
                .fetch_optional(&self.pool)
                .await?;

        Ok(row.map(
            |(role_str, content, parts_json, visibility_str, fidelity_raw, trust_level_str)| {
                let parts = parse_parts_json(&role_str, &parts_json);
                Message {
                    role: parse_role(&role_str),
                    content,
                    parts,
                    metadata: MessageMetadata {
                        visibility: MessageVisibility::from_db_str(&visibility_str),
                        compacted_at: None,
                        deferred_summary: None,
                        focus_pinned: false,
                        focus_marker_id: None,
                        db_id: Some(message_id.0),
                        fidelity_tag: if fidelity_raw == 0 {
                            None
                        } else {
                            u8::try_from(fidelity_raw)
                                .ok()
                                .map(ContextFidelity::from_u8)
                        },
                        embedding: None,
                        trust_level: parse_persisted_trust_level(trust_level_str.as_deref()),
                        origin: None,
                        subgoal_id: None,
                        request_policy: None,
                    },
                }
            },
        ))
    }

    /// Fetch messages by a list of IDs in a single query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn messages_by_ids(
        &self,
        ids: &[MessageId],
    ) -> Result<Vec<(MessageId, Message)>, MemoryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let placeholders = zeph_db::placeholder_list(1, ids.len());
        let parts_select = <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("parts");

        let agent_filter = agent_visible_sql("visibility");
        let query = format!(
            "SELECT id, role, content, {parts_select} AS parts FROM messages \
             WHERE id IN ({placeholders}) AND {agent_filter} AND deleted_at IS NULL"
        );
        let mut q =
            zeph_db::query_as::<_, (MessageId, String, String, String)>(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }

        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .into_iter()
            .map(|(id, role_str, content, parts_json)| {
                let parts = parse_parts_json(&role_str, &parts_json);
                (
                    id,
                    Message {
                        role: parse_role(&role_str),
                        content,
                        parts,
                        metadata: MessageMetadata {
                            db_id: Some(id.0),
                            ..MessageMetadata::default()
                        },
                    },
                )
            })
            .collect())
    }

    /// Return message IDs and content for messages without embeddings.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn unembedded_message_ids(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<(MessageId, ConversationId, String, String)>, MemoryError> {
        let effective_limit = limit.map_or(i64::MAX, |l| i64::try_from(l).unwrap_or(i64::MAX));

        let rows: Vec<(MessageId, ConversationId, String, String)> = zeph_db::query_as(sql!(
            "SELECT m.id, m.conversation_id, m.role, m.content \
             FROM messages m \
             LEFT JOIN embeddings_metadata em ON m.id = em.message_id \
             WHERE em.id IS NULL AND m.deleted_at IS NULL \
             ORDER BY m.id ASC \
             LIMIT ?"
        ))
        .bind(effective_limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    /// Count messages that have no embedding yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn count_unembedded_messages(&self) -> Result<usize, MemoryError> {
        let row: (i64,) = zeph_db::query_as(sql!(
            "SELECT COUNT(*) FROM messages m \
             LEFT JOIN embeddings_metadata em ON m.id = em.message_id \
             WHERE em.id IS NULL AND m.deleted_at IS NULL"
        ))
        .fetch_one(&self.pool)
        .await?;
        Ok(usize::try_from(row.0).unwrap_or(usize::MAX))
    }

    /// Stream message IDs and content for messages without embeddings, one row at a time.
    ///
    /// Executes the same query as [`Self::unembedded_message_ids`] but returns a streaming
    /// cursor instead of loading all rows into a `Vec`. The `SQLite` read transaction is held
    /// for the duration of iteration; callers must not write to `embeddings_metadata` while
    /// the stream is live (use a separate async task for writes).
    ///
    /// # Errors
    ///
    /// Yields a [`MemoryError`] if the query or row decoding fails.
    pub fn stream_unembedded_messages(
        &self,
        limit: i64,
    ) -> impl futures::Stream<Item = Result<(MessageId, ConversationId, String, String), MemoryError>> + '_
    {
        zeph_db::query_as(sql!(
            "SELECT m.id, m.conversation_id, m.role, m.content \
             FROM messages m \
             LEFT JOIN embeddings_metadata em ON m.id = em.message_id \
             WHERE em.id IS NULL AND m.deleted_at IS NULL \
             ORDER BY m.id ASC \
             LIMIT ?"
        ))
        .bind(limit)
        .fetch(&self.pool)
        .map_err(MemoryError::from)
    }

    /// Count the number of messages in a conversation.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn count_messages(
        &self,
        conversation_id: ConversationId,
    ) -> Result<i64, MemoryError> {
        let row: (i64,) = zeph_db::query_as(sql!(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ? AND deleted_at IS NULL"
        ))
        .bind(conversation_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Count messages in a conversation with id greater than `after_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn count_messages_after(
        &self,
        conversation_id: ConversationId,
        after_id: MessageId,
    ) -> Result<i64, MemoryError> {
        let row: (i64,) =
            zeph_db::query_as(
                sql!("SELECT COUNT(*) FROM messages WHERE conversation_id = ? AND id > ? AND deleted_at IS NULL"),
            )
            .bind(conversation_id)
            .bind(after_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.0)
    }

    /// Full-text keyword search over messages using FTS5.
    ///
    /// Returns message IDs with BM25 relevance scores (lower = more relevant,
    /// negated to positive for consistency with vector scores).
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn keyword_search(
        &self,
        query: &str,
        limit: usize,
        conversation_id: Option<ConversationId>,
    ) -> Result<Vec<(MessageId, f64)>, MemoryError> {
        let effective_limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let safe_query = sanitize_fts_query(query);
        if safe_query.is_empty() {
            return Ok(Vec::new());
        }

        let agent_filter = agent_visible_sql("m.visibility");
        let rows: Vec<(MessageId, f64)> = if let Some(cid) = conversation_id {
            let sql = zeph_db::rewrite_placeholders(&format!(
                "SELECT m.id, -rank AS score \
                 FROM messages_fts f \
                 JOIN messages m ON m.id = f.rowid \
                 WHERE messages_fts MATCH ? AND m.conversation_id = ? AND {agent_filter} AND m.deleted_at IS NULL \
                 ORDER BY rank \
                 LIMIT ?"
            ));
            zeph_db::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&safe_query)
                .bind(cid)
                .bind(effective_limit)
                .fetch_all(&self.pool)
                .await?
        } else {
            let sql = zeph_db::rewrite_placeholders(&format!(
                "SELECT m.id, -rank AS score \
                 FROM messages_fts f \
                 JOIN messages m ON m.id = f.rowid \
                 WHERE messages_fts MATCH ? AND {agent_filter} AND m.deleted_at IS NULL \
                 ORDER BY rank \
                 LIMIT ?"
            ));
            zeph_db::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&safe_query)
                .bind(effective_limit)
                .fetch_all(&self.pool)
                .await?
        };

        Ok(rows)
    }

    /// Full-text keyword search over messages using FTS5, filtered by a `created_at` time range.
    ///
    /// Used by the `Episodic` recall path to combine keyword matching with temporal filtering.
    /// Temporal keywords are stripped from `query` by the caller before this method is invoked
    /// (see `strip_temporal_keywords`) to prevent BM25 score distortion.
    ///
    /// `after` and `before` are `SQLite` datetime strings in `YYYY-MM-DD HH:MM:SS` format (UTC).
    /// `None` means "no bound" on that side.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn keyword_search_with_time_range(
        &self,
        query: &str,
        limit: usize,
        conversation_id: Option<ConversationId>,
        after: Option<&str>,
        before: Option<&str>,
    ) -> Result<Vec<(MessageId, f64)>, MemoryError> {
        let effective_limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let safe_query = sanitize_fts_query(query);
        if safe_query.is_empty() {
            return Ok(Vec::new());
        }

        // Build time-range clauses dynamically. Both bounds are optional.
        let after_clause = if after.is_some() {
            " AND m.created_at > ?"
        } else {
            ""
        };
        let before_clause = if before.is_some() {
            " AND m.created_at < ?"
        } else {
            ""
        };
        let conv_clause = if conversation_id.is_some() {
            " AND m.conversation_id = ?"
        } else {
            ""
        };

        let agent_filter = agent_visible_sql("m.visibility");
        let sql = zeph_db::rewrite_placeholders(&format!(
            "SELECT m.id, -rank AS score \
             FROM messages_fts f \
             JOIN messages m ON m.id = f.rowid \
             WHERE messages_fts MATCH ? AND {agent_filter} AND m.deleted_at IS NULL\
             {after_clause}{before_clause}{conv_clause} \
             ORDER BY rank \
             LIMIT ?"
        ));

        let mut q =
            zeph_db::query_as::<_, (MessageId, f64)>(sqlx::AssertSqlSafe(sql)).bind(&safe_query);
        if let Some(a) = after {
            q = q.bind(a);
        }
        if let Some(b) = before {
            q = q.bind(b);
        }
        if let Some(cid) = conversation_id {
            q = q.bind(cid);
        }
        q = q.bind(effective_limit);

        Ok(q.fetch_all(&self.pool).await?)
    }

    /// Fetch creation timestamps (Unix epoch seconds) for the given message IDs.
    ///
    /// Messages without a `created_at` column fall back to 0.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    #[tracing::instrument(name = "memory.store.message_timestamps", skip(self, ids), fields(count = ids.len()))]
    pub async fn message_timestamps(
        &self,
        ids: &[MessageId],
    ) -> Result<std::collections::HashMap<MessageId, i64>, MemoryError> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let placeholders: String =
            zeph_db::rewrite_placeholders(&ids.iter().map(|_| "?").collect::<Vec<_>>().join(","));
        let epoch_expr = <ActiveDialect as zeph_db::dialect::Dialect>::epoch_from_col("created_at");
        let query = format!(
            "SELECT id, {epoch_expr} FROM messages WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        );
        let mut q = zeph_db::query_as::<_, (MessageId, i64)>(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }

        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    /// Load a range of messages after a given message ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn load_messages_range(
        &self,
        conversation_id: ConversationId,
        after_message_id: MessageId,
        limit: usize,
    ) -> Result<Vec<(MessageId, String, String)>, MemoryError> {
        let effective_limit = i64::try_from(limit).unwrap_or(i64::MAX);

        let rows: Vec<(MessageId, String, String)> = zeph_db::query_as(sql!(
            "SELECT id, role, content FROM messages \
             WHERE conversation_id = ? AND id > ? AND deleted_at IS NULL \
             ORDER BY id ASC LIMIT ?"
        ))
        .bind(conversation_id)
        .bind(after_message_id)
        .bind(effective_limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    // ── Eviction helpers ──────────────────────────────────────────────────────

    /// Return all non-deleted message IDs with their eviction metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_eviction_candidates(
        &self,
    ) -> Result<Vec<crate::eviction::EvictionEntry>, crate::error::MemoryError> {
        // `created_at`/`last_accessed` are `TIMESTAMPTZ` on Postgres (`TEXT` on SQLite); project
        // both through `Dialect::select_as_text` so they decode into the `String`/`Option<String>`
        // fields below. `access_count` is `INTEGER` (`INT4`) on Postgres, so it decodes as `i32`,
        // not `i64`.
        let created_at_sel =
            <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("created_at");
        let last_accessed_sel =
            <ActiveDialect as zeph_db::dialect::Dialect>::select_as_text("last_accessed");
        let raw = format!(
            "SELECT id, {created_at_sel}, {last_accessed_sel}, access_count \
             FROM messages WHERE deleted_at IS NULL"
        );
        let query_sql = zeph_db::rewrite_placeholders(&raw);
        let rows: Vec<(MessageId, String, Option<String>, i32)> =
            zeph_db::query_as(sqlx::AssertSqlSafe(query_sql))
                .fetch_all(&self.pool)
                .await?;

        Ok(rows
            .into_iter()
            .map(
                |(id, created_at, last_accessed, access_count)| crate::eviction::EvictionEntry {
                    id,
                    created_at,
                    last_accessed,
                    access_count: access_count.try_into().unwrap_or(0),
                },
            )
            .collect())
    }

    /// Soft-delete a set of messages by marking `deleted_at`.
    ///
    /// Soft-deleted messages are excluded from all history queries.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn soft_delete_messages(
        &self,
        ids: &[MessageId],
    ) -> Result<(), crate::error::MemoryError> {
        if ids.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(MAX_BATCH) {
            let placeholders = placeholder_list(1, chunk.len());
            let sql = format!(
                "UPDATE messages SET deleted_at = CURRENT_TIMESTAMP \
                 WHERE id IN ({placeholders}) AND deleted_at IS NULL"
            );
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(sql));
            for &id in chunk {
                q = q.bind(id);
            }
            q.execute(&self.pool).await?;
        }
        Ok(())
    }

    /// Return IDs of soft-deleted messages that have not yet been cleaned from Qdrant.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_soft_deleted_message_ids(
        &self,
    ) -> Result<Vec<MessageId>, crate::error::MemoryError> {
        let rows: Vec<(MessageId,)> = zeph_db::query_as(sql!(
            "SELECT id FROM messages WHERE deleted_at IS NOT NULL AND qdrant_cleaned = FALSE"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Filter `candidate_ids` to retain only IDs that are NOT covered by any
    /// summary's `[first_message_id, last_message_id]` range (MM-F4, #3341).
    ///
    /// Returns the **safe-to-delete** subset: candidate IDs that do not fall inside
    /// any summary range. This enforces the data-integrity invariant that raw episodes
    /// referenced by a summary can never be soft-deleted by the eviction sweep.
    ///
    /// Batched at `MAX_BATCH = 490` placeholders per chunk to stay under the `SQLite`
    /// 999-parameter limit. The `idx_summaries_message_range` partial index (migration 077)
    /// makes the inner `NOT EXISTS` range probe efficient.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError`] if the underlying query fails.
    pub async fn filter_out_preserved_episode_ids(
        &self,
        candidate_ids: &[MessageId],
    ) -> Result<Vec<MessageId>, crate::error::MemoryError> {
        if candidate_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut safe_to_delete: Vec<MessageId> = Vec::with_capacity(candidate_ids.len());
        for chunk in candidate_ids.chunks(MAX_BATCH) {
            let placeholders = placeholder_list(1, chunk.len());
            let sql = format!(
                "SELECT m.id \
                   FROM messages m \
                  WHERE m.id IN ({placeholders}) \
                    AND NOT EXISTS ( \
                          SELECT 1 \
                            FROM summaries s \
                           WHERE s.first_message_id IS NOT NULL \
                             AND s.last_message_id IS NOT NULL \
                             AND m.id >= s.first_message_id \
                             AND m.id <= s.last_message_id \
                        )"
            );
            let mut q = zeph_db::query_as::<_, (MessageId,)>(sqlx::AssertSqlSafe(sql));
            for &id in chunk {
                q = q.bind(id);
            }
            let rows: Vec<(MessageId,)> = q.fetch_all(&self.pool).await?;
            safe_to_delete.extend(rows.into_iter().map(|(id,)| id));
        }
        Ok(safe_to_delete)
    }

    /// Mark a set of soft-deleted messages as Qdrant-cleaned.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn mark_qdrant_cleaned(
        &self,
        ids: &[MessageId],
    ) -> Result<(), crate::error::MemoryError> {
        if ids.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(MAX_BATCH) {
            let placeholders = placeholder_list(1, chunk.len());
            let sql =
                format!("UPDATE messages SET qdrant_cleaned = TRUE WHERE id IN ({placeholders})");
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(sql));
            for &id in chunk {
                q = q.bind(id);
            }
            q.execute(&self.pool).await?;
        }
        Ok(())
    }

    /// Fetch `importance_score` values for the given message IDs.
    ///
    /// Messages missing from the table fall back to 0.5 (neutral) and are omitted from the map.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn fetch_importance_scores(
        &self,
        ids: &[MessageId],
    ) -> Result<std::collections::HashMap<MessageId, f64>, MemoryError> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = zeph_db::placeholder_list(1, ids.len());
        let query = format!(
            "SELECT id, importance_score FROM messages WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        );
        let mut q = zeph_db::query_as::<_, (MessageId, f64)>(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    /// Increment `access_count` and set `last_accessed = CURRENT_TIMESTAMP` for the given IDs.
    ///
    /// Skips the update when `ids` is empty.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn increment_access_counts(&self, ids: &[MessageId]) -> Result<(), MemoryError> {
        if ids.is_empty() {
            return Ok(());
        }
        let placeholders = zeph_db::placeholder_list(1, ids.len());
        let query = format!(
            "UPDATE messages SET access_count = access_count + 1, last_accessed = CURRENT_TIMESTAMP \
             WHERE id IN ({placeholders})"
        );
        let mut q = zeph_db::query(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }
        q.execute(&self.pool).await?;
        Ok(())
    }

    /// Fetch `access_count` for the given message IDs.
    ///
    /// Messages not found or already deleted are omitted from the result.
    ///
    /// Used by the MEMTIER cognitive signal to approximate message importance
    /// based on access frequency.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    #[tracing::instrument(name = "memory.store.message_access_counts", skip(self, ids), fields(count = ids.len()))]
    pub async fn message_access_counts(
        &self,
        ids: &[MessageId],
    ) -> Result<std::collections::HashMap<MessageId, i64>, MemoryError> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = zeph_db::placeholder_list(1, ids.len());
        let query = format!(
            "SELECT id, CAST(access_count AS BIGINT) AS access_count FROM messages \
             WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        );
        let mut q = zeph_db::query_as::<_, (MessageId, i64)>(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    // ── Tier promotion helpers ─────────────────────────────────────────────────

    /// Return episodic messages with `session_count >= min_sessions`, ordered by
    /// session count descending then importance score descending.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn find_promotion_candidates(
        &self,
        min_sessions: u32,
        batch_size: usize,
    ) -> Result<Vec<PromotionCandidate>, MemoryError> {
        let limit = i64::try_from(batch_size).unwrap_or(i64::MAX);
        let min = i64::from(min_sessions);
        // `session_count` is `INTEGER` (`INT4`) on Postgres, so it must be cast to `BIGINT`
        // to decode into the `i64` tuple field below (mirrors `message_access_counts`).
        let rows: Vec<(MessageId, ConversationId, String, i64, f64)> = zeph_db::query_as(sql!(
            "SELECT id, conversation_id, content, \
                    CAST(session_count AS BIGINT) AS session_count, importance_score \
             FROM messages \
             WHERE tier = 'episodic' AND session_count >= ? AND deleted_at IS NULL \
             ORDER BY session_count DESC, importance_score DESC \
             LIMIT ?"
        ))
        .bind(min)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(
                |(id, conversation_id, content, session_count, importance_score)| {
                    PromotionCandidate {
                        id,
                        conversation_id,
                        content,
                        session_count: session_count.try_into().unwrap_or(0),
                        importance_score,
                    }
                },
            )
            .collect())
    }

    /// Count messages per tier (episodic, semantic) that are not deleted.
    ///
    /// Returns `(episodic_count, semantic_count)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn count_messages_by_tier(&self) -> Result<(i64, i64), MemoryError> {
        let rows: Vec<(String, i64)> = zeph_db::query_as(sql!(
            "SELECT tier, COUNT(*) FROM messages \
             WHERE deleted_at IS NULL AND tier IN ('episodic', 'semantic') \
             GROUP BY tier"
        ))
        .fetch_all(&self.pool)
        .await?;

        let mut episodic = 0i64;
        let mut semantic = 0i64;
        for (tier, count) in rows {
            match tier.as_str() {
                "episodic" => episodic = count,
                "semantic" => semantic = count,
                _ => {}
            }
        }
        Ok((episodic, semantic))
    }

    /// Count semantic facts (tier='semantic', not deleted).
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn count_semantic_facts(&self) -> Result<i64, MemoryError> {
        let row: (i64,) = zeph_db::query_as(sql!(
            "SELECT COUNT(*) FROM messages WHERE tier = 'semantic' AND deleted_at IS NULL"
        ))
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Promote a set of episodic messages to semantic tier in a single transaction.
    ///
    /// Within one transaction:
    /// 1. Inserts a new message with `tier='semantic'` and `promotion_timestamp=unixepoch()`.
    /// 2. Soft-deletes the original episodic messages and marks them `qdrant_cleaned=0`
    ///    so the eviction sweep picks up their Qdrant vectors.
    ///
    /// Returns the `MessageId` of the new semantic message.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction fails.
    pub async fn promote_to_semantic(
        &self,
        conversation_id: ConversationId,
        merged_content: &str,
        original_ids: &[MessageId],
    ) -> Result<MessageId, MemoryError> {
        if original_ids.is_empty() {
            return Err(MemoryError::InvalidInput(
                "promote_to_semantic: original_ids must not be empty".into(),
            ));
        }

        // Acquire the write lock immediately (BEGIN IMMEDIATE) to avoid the DEFERRED read->write
        // upgrade race that causes SQLITE_BUSY when a concurrent writer holds the lock.
        let mut tx = begin_write(&self.pool).await?;

        // Insert the new semantic fact.
        let epoch_now = <zeph_db::ActiveDialect as zeph_db::dialect::Dialect>::EPOCH_NOW;
        let promote_insert_raw = format!(
            "INSERT INTO messages \
             (conversation_id, role, content, parts, visibility, \
              tier, promotion_timestamp) \
             VALUES (?, 'assistant', ?, '[]', 'agent_only', 'semantic', {epoch_now}) \
             RETURNING id"
        );
        let promote_insert_sql = zeph_db::rewrite_placeholders(&promote_insert_raw);
        let row: (MessageId,) = zeph_db::query_as(sqlx::AssertSqlSafe(promote_insert_sql))
            .bind(conversation_id)
            .bind(merged_content)
            .fetch_one(&mut *tx)
            .await?;

        let new_id = row.0;

        // Soft-delete originals and reset qdrant_cleaned so eviction sweep removes vectors.
        for &id in original_ids {
            zeph_db::query(sql!(
                "UPDATE messages \
                 SET deleted_at = CURRENT_TIMESTAMP, qdrant_cleaned = FALSE \
                 WHERE id = ? AND deleted_at IS NULL"
            ))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(new_id)
    }

    /// Manually promote a set of messages to semantic tier without merging.
    ///
    /// Sets `tier='semantic'` and `promotion_timestamp=unixepoch()` for the given IDs.
    /// Does NOT soft-delete the originals — use this for direct user-requested promotion.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn manual_promote(&self, ids: &[MessageId]) -> Result<usize, MemoryError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let epoch_now = <zeph_db::ActiveDialect as zeph_db::dialect::Dialect>::EPOCH_NOW;
        let mut count = 0usize;
        for chunk in ids.chunks(MAX_BATCH) {
            let placeholders = placeholder_list(1, chunk.len());
            let manual_promote_sql = format!(
                "UPDATE messages \
                 SET tier = 'semantic', promotion_timestamp = {epoch_now} \
                 WHERE id IN ({placeholders}) AND deleted_at IS NULL AND tier = 'episodic'"
            );
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(manual_promote_sql));
            for &id in chunk {
                q = q.bind(id);
            }
            let result = q.execute(&self.pool).await?;
            count += usize::try_from(result.rows_affected()).unwrap_or(0);
        }
        Ok(count)
    }

    /// Increment `session_count` for all episodic messages in a conversation.
    ///
    /// Called when a session restores an existing conversation to mark that messages
    /// were accessed in a new session. Only episodic (non-deleted) messages are updated.
    ///
    /// # Errors
    ///
    /// Returns an error if the database update fails.
    pub async fn increment_session_counts_for_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Result<(), MemoryError> {
        zeph_db::query(sql!(
            "UPDATE messages SET session_count = session_count + 1 \
             WHERE conversation_id = ? AND tier = 'episodic' AND deleted_at IS NULL"
        ))
        .bind(conversation_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch the tier string for each of the given message IDs.
    ///
    /// Messages not found or already deleted are omitted from the result.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    #[tracing::instrument(name = "memory.store.fetch_tiers", skip(self, ids), fields(count = ids.len()))]
    pub async fn fetch_tiers(
        &self,
        ids: &[MessageId],
    ) -> Result<std::collections::HashMap<MessageId, String>, MemoryError> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = zeph_db::placeholder_list(1, ids.len());
        let query = format!(
            "SELECT id, tier FROM messages WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        );
        let mut q = zeph_db::query_as::<_, (MessageId, String)>(sqlx::AssertSqlSafe(query));
        for &id in ids {
            q = q.bind(id);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    /// Return all conversation IDs that have at least one non-consolidated original message.
    ///
    /// Used by the consolidation sweep to find conversations that need processing.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub async fn conversations_with_unconsolidated_messages(
        &self,
    ) -> Result<Vec<ConversationId>, MemoryError> {
        let rows: Vec<(ConversationId,)> = zeph_db::query_as(sql!(
            "SELECT DISTINCT conversation_id FROM messages \
             WHERE consolidated = FALSE AND deleted_at IS NULL"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Fetch a batch of non-consolidated original messages for the consolidation sweep.
    ///
    /// Returns `(id, content)` pairs for messages that have not yet been processed by the
    /// consolidation loop (`consolidated = 0`) and are not soft-deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub async fn find_unconsolidated_messages(
        &self,
        conversation_id: ConversationId,
        limit: usize,
    ) -> Result<Vec<(MessageId, String)>, MemoryError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<(MessageId, String)> = zeph_db::query_as(sql!(
            "SELECT id, content FROM messages \
             WHERE conversation_id = ? \
               AND consolidated = FALSE \
               AND deleted_at IS NULL \
             ORDER BY id ASC \
             LIMIT ?"
        ))
        .bind(conversation_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Look up which consolidated entry (if any) covers the given original message.
    ///
    /// Returns the `consolidated_id` of the first consolidation product that lists `source_id`
    /// in its sources, or `None` if no consolidated entry covers it.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub async fn find_consolidated_for_source(
        &self,
        source_id: MessageId,
    ) -> Result<Option<MessageId>, MemoryError> {
        let row: Option<(MessageId,)> = zeph_db::query_as(sql!(
            "SELECT consolidated_id FROM memory_consolidation_sources \
             WHERE source_id = ? \
             LIMIT 1"
        ))
        .bind(source_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id,)| id))
    }

    /// Insert a consolidated message and record its source linkage in a single transaction.
    ///
    /// Atomically:
    /// 1. Inserts the consolidated message with `consolidated = 1` and the given confidence.
    /// 2. Inserts rows into `memory_consolidation_sources` for each source ID.
    /// 3. Marks each source message's `consolidated = 1` so future sweeps skip them.
    ///
    /// If `confidence < confidence_threshold` the operation is skipped and `false` is returned.
    ///
    /// # Errors
    ///
    /// Returns an error if any database operation fails. The transaction is rolled back automatically
    /// on failure so no partial state is written.
    pub async fn apply_consolidation_merge(
        &self,
        conversation_id: ConversationId,
        role: &str,
        merged_content: &str,
        source_ids: &[MessageId],
        confidence: f32,
        confidence_threshold: f32,
    ) -> Result<bool, MemoryError> {
        if confidence < confidence_threshold {
            return Ok(false);
        }
        if source_ids.is_empty() {
            return Ok(false);
        }

        let mut tx = self.pool.begin().await?;

        let importance = crate::semantic::importance::compute_importance(merged_content, role);
        let row: (MessageId,) = zeph_db::query_as(sql!(
            "INSERT INTO messages \
               (conversation_id, role, content, parts, visibility, \
                importance_score, consolidated, consolidation_confidence) \
             VALUES (?, ?, ?, '[]', 'both', ?, TRUE, ?) \
             RETURNING id"
        ))
        .bind(conversation_id)
        .bind(role)
        .bind(merged_content)
        .bind(importance)
        .bind(confidence)
        .fetch_one(&mut *tx)
        .await?;
        let consolidated_id = row.0;

        for chunk in source_ids.chunks(MAX_BATCH) {
            let values_list: String = chunk
                .iter()
                .map(|_| "(?, ?)")
                .collect::<Vec<_>>()
                .join(", ");
            let consol_sql = zeph_db::rewrite_placeholders(&format!(
                "{} INTO memory_consolidation_sources (consolidated_id, source_id) VALUES {values_list}{}",
                <ActiveDialect as zeph_db::dialect::Dialect>::INSERT_IGNORE,
                <ActiveDialect as zeph_db::dialect::Dialect>::CONFLICT_NOTHING,
            ));
            let mut insert_q = zeph_db::query(sqlx::AssertSqlSafe(consol_sql));
            for &source_id in chunk {
                insert_q = insert_q.bind(consolidated_id).bind(source_id);
            }
            insert_q.execute(&mut *tx).await?;

            // Mark originals as consolidated so future sweeps skip them.
            let in_list: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let update_sql = zeph_db::rewrite_placeholders(&format!(
                "UPDATE messages SET consolidated = TRUE WHERE id IN ({in_list})"
            ));
            let mut update_q = zeph_db::query(sqlx::AssertSqlSafe(update_sql));
            for &source_id in chunk {
                update_q = update_q.bind(source_id);
            }
            update_q.execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(true)
    }

    /// Update an existing consolidated message in-place with new content.
    ///
    /// Atomically:
    /// 1. Updates `content` and `consolidation_confidence` on `target_id`.
    /// 2. Inserts rows into `memory_consolidation_sources` linking `target_id` → each source.
    /// 3. Marks each source message's `consolidated = 1`.
    ///
    /// If `confidence < confidence_threshold` the operation is skipped and `false` is returned.
    ///
    /// # Errors
    ///
    /// Returns an error if any database operation fails.
    pub async fn apply_consolidation_update(
        &self,
        target_id: MessageId,
        new_content: &str,
        additional_source_ids: &[MessageId],
        confidence: f32,
        confidence_threshold: f32,
    ) -> Result<bool, MemoryError> {
        if confidence < confidence_threshold {
            return Ok(false);
        }

        let mut tx = self.pool.begin().await?;

        zeph_db::query(sql!(
            "UPDATE messages SET content = ?, consolidation_confidence = ?, consolidated = TRUE WHERE id = ?"
        ))
        .bind(new_content)
        .bind(confidence)
        .bind(target_id)
        .execute(&mut *tx)
        .await?;

        for chunk in additional_source_ids.chunks(MAX_BATCH) {
            let values_list: String = chunk
                .iter()
                .map(|_| "(?, ?)")
                .collect::<Vec<_>>()
                .join(", ");
            let consol_sql = zeph_db::rewrite_placeholders(&format!(
                "{} INTO memory_consolidation_sources (consolidated_id, source_id) VALUES {values_list}{}",
                <ActiveDialect as zeph_db::dialect::Dialect>::INSERT_IGNORE,
                <ActiveDialect as zeph_db::dialect::Dialect>::CONFLICT_NOTHING,
            ));
            let mut insert_q = zeph_db::query(sqlx::AssertSqlSafe(consol_sql));
            for &source_id in chunk {
                insert_q = insert_q.bind(target_id).bind(source_id);
            }
            insert_q.execute(&mut *tx).await?;

            let in_list: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let update_sql = zeph_db::rewrite_placeholders(&format!(
                "UPDATE messages SET consolidated = TRUE WHERE id IN ({in_list})"
            ));
            let mut update_q = zeph_db::query(sqlx::AssertSqlSafe(update_sql));
            for &source_id in chunk {
                update_q = update_q.bind(source_id);
            }
            update_q.execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(true)
    }

    // ── Forgetting sweep helpers ───────────────────────────────────────────────

    /// Set `importance_score` for a single message by ID.
    ///
    /// Used in tests and by forgetting sweep helpers.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn set_importance_score(&self, id: MessageId, score: f64) -> Result<(), MemoryError> {
        zeph_db::query(sql!(
            "UPDATE messages SET importance_score = ? WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(score)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Get `importance_score` for a single message by ID.
    ///
    /// Returns `None` if the message does not exist or is deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub async fn get_importance_score(&self, id: MessageId) -> Result<Option<f64>, MemoryError> {
        let row: Option<(f64,)> = zeph_db::query_as(sql!(
            "SELECT importance_score FROM messages WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(s,)| s))
    }

    /// Increment `access_count` and update `last_accessed` for a batch of messages.
    ///
    /// Alias used in forgetting tests; forwards to `increment_access_counts`.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn batch_increment_access_count(&self, ids: &[MessageId]) -> Result<(), MemoryError> {
        self.increment_access_counts(ids).await
    }

    /// Mark a set of messages as consolidated (`consolidated = 1`).
    ///
    /// Used in tests to simulate the state after consolidation.
    ///
    /// # Errors
    ///
    /// Returns an error if the update fails.
    pub async fn mark_messages_consolidated(&self, ids: &[i64]) -> Result<(), MemoryError> {
        if ids.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(MAX_BATCH) {
            let placeholders = placeholder_list(1, chunk.len());
            let sql =
                format!("UPDATE messages SET consolidated = TRUE WHERE id IN ({placeholders})");
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(sql));
            for &id in chunk {
                q = q.bind(id);
            }
            q.execute(&self.pool).await?;
        }
        Ok(())
    }

    /// Execute the three-phase forgetting sweep (`SleepGate`) inside a single transaction.
    ///
    /// **Phase 1** — Downscale all active non-consolidated importance scores by `decay_rate`.
    /// **Phase 2** — Undo the decay for messages accessed within `replay_window_hours` or
    ///   with `access_count >= replay_min_access_count` (undo current sweep's decay only).
    /// **Phase 3** — Soft-delete messages below `forgetting_floor` that are not protected
    ///   by recent access (`protect_recent_hours`) or high access count
    ///   (`protect_min_access_count`). Uses `batch_size` as a row-count cap.
    ///
    /// All phases commit atomically: concurrent readers see either the pre-sweep or
    /// post-sweep state, never an intermediate.
    ///
    /// # Errors
    ///
    /// Returns an error if any database operation fails.
    pub async fn run_forgetting_sweep_tx(
        &self,
        config: &zeph_common::config::memory::ForgettingConfig,
    ) -> Result<crate::forgetting::ForgettingResult, MemoryError> {
        let mut tx = self.pool.begin().await?;

        let decay = f64::from(config.decay_rate);
        let floor = f64::from(config.forgetting_floor);
        let batch = i64::try_from(config.sweep_batch_size).unwrap_or(i64::MAX);
        let replay_window_secs = i64::from(config.replay_window_hours) * 3600;
        let replay_min_access = i64::from(config.replay_min_access_count);
        let protect_window_secs = i64::from(config.protect_recent_hours) * 3600;
        let protect_min_access = i64::from(config.protect_min_access_count);

        // Phase 1: downscale all active, non-consolidated messages (limited to batch_size).
        // We target a specific set of IDs to respect sweep_batch_size.
        let candidate_ids: Vec<(MessageId,)> = zeph_db::query_as(sql!(
            "SELECT id FROM messages \
             WHERE deleted_at IS NULL AND consolidated = FALSE \
             ORDER BY importance_score ASC \
             LIMIT ?"
        ))
        .bind(batch)
        .fetch_all(&mut *tx)
        .await?;

        let downscaled = u32::try_from(candidate_ids.len()).unwrap_or(u32::MAX);

        if downscaled > 0 {
            let placeholders = zeph_db::placeholder_list(1, candidate_ids.len());
            let downscale_sql = format!(
                "UPDATE messages SET importance_score = importance_score * (1.0 - {decay}) \
                 WHERE id IN ({placeholders})"
            );
            let mut q = zeph_db::query(sqlx::AssertSqlSafe(downscale_sql));
            for &(id,) in &candidate_ids {
                q = q.bind(id);
            }
            q.execute(&mut *tx).await?;
        }

        // Phase 2: selective replay — undo decay for recently-accessed messages.
        // Formula: score / (1 - decay_rate) restores the current sweep's downscaling.
        // Cap at 1.0 to avoid exceeding the maximum importance score.
        // Scoped to the Phase 1 batch only: messages not decayed this sweep must not
        // have their scores inflated by the inverse formula.
        let replayed = if downscaled > 0 {
            let replay_placeholders: String = candidate_ids
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            let epoch_now = <ActiveDialect as zeph_db::dialect::Dialect>::EPOCH_NOW;
            let last_accessed_epoch =
                <ActiveDialect as zeph_db::dialect::Dialect>::epoch_from_col("last_accessed");
            let least_fn = <ActiveDialect as zeph_db::dialect::Dialect>::LEAST_FN;
            let replay_sql = zeph_db::rewrite_placeholders(&format!(
                "UPDATE messages \
                 SET importance_score = {least_fn}(1.0, importance_score / (1.0 - {decay})) \
                 WHERE id IN ({replay_placeholders}) \
                 AND (\
                     (last_accessed IS NOT NULL \
                      AND {last_accessed_epoch} >= {epoch_now} - ?) \
                     OR access_count >= ?\
                 )"
            ));
            let mut rq = zeph_db::query(sqlx::AssertSqlSafe(replay_sql));
            for &(id,) in &candidate_ids {
                rq = rq.bind(id);
            }
            let replay_result = rq
                .bind(replay_window_secs)
                .bind(replay_min_access)
                .execute(&mut *tx)
                .await?;
            u32::try_from(replay_result.rows_affected()).unwrap_or(u32::MAX)
        } else {
            0
        };

        // Phase 3: targeted forgetting — soft-delete low-score unprotected messages.
        let epoch_now = <ActiveDialect as zeph_db::dialect::Dialect>::EPOCH_NOW;
        let last_accessed_epoch =
            <ActiveDialect as zeph_db::dialect::Dialect>::epoch_from_col("last_accessed");
        let prune_sql = zeph_db::rewrite_placeholders(&format!(
            "UPDATE messages \
             SET deleted_at = CURRENT_TIMESTAMP \
             WHERE deleted_at IS NULL AND consolidated = FALSE \
             AND importance_score < {floor} \
             AND (\
                 last_accessed IS NULL \
                 OR {last_accessed_epoch} < {epoch_now} - ?\
             ) \
             AND access_count < ?"
        ));
        let prune_result = zeph_db::query(sqlx::AssertSqlSafe(prune_sql))
            .bind(protect_window_secs)
            .bind(protect_min_access)
            .execute(&mut *tx)
            .await?;
        let pruned = u32::try_from(prune_result.rows_affected()).unwrap_or(u32::MAX);

        tx.commit().await?;

        Ok(crate::forgetting::ForgettingResult {
            downscaled,
            replayed,
            pruned,
        })
    }
}

/// A candidate message for tier promotion, returned by [`SqliteStore::find_promotion_candidates`].
#[derive(Debug, Clone)]
pub struct PromotionCandidate {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub content: String,
    pub session_count: u32,
    pub importance_score: f64,
}

#[cfg(test)]
mod tests;
