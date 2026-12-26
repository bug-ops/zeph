// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! All-Mem lifelong memory consolidation (#2270).
//!
//! Provides a background sweep loop that periodically clusters semantically similar messages
//! and merges them into consolidated entries via LLM. Originals are never deleted — they are
//! marked as consolidated (`consolidated = 1`) and deprioritized in recall over time via
//! temporal decay.
//!
//! # Transaction safety
//!
//! Every `MERGE` operation runs inside a single `SQLite` transaction via
//! `SqliteStore::apply_consolidation_merge`. Partial state is never written.
//!
//! # Clustering
//!
//! Uses in-memory cosine similarity over the batch (same pattern as `tiers.rs`), not Qdrant.
//! This keeps the feature independent of optional infrastructure.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use zeph_db::sql;
use zeph_llm::any::AnyProvider;
use zeph_llm::provider::LlmProvider as _;

use crate::error::MemoryError;
use crate::store::SqliteStore;
use zeph_common::math::cosine_similarity;

/// Topology operation proposed by the LLM for memory consolidation.
///
/// MVP includes `Merge` and `Update` only. `Split` is deferred — the trigger
/// condition (a single entry being "too broad") requires a separate sweep strategy
/// not based on similarity clustering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TopologyOp {
    /// Merge N similar messages into one consolidated entry.
    Merge {
        source_ids: Vec<i64>,
        merged_content: String,
        confidence: f32,
    },
    /// Update/refine an existing consolidated entry with new evidence.
    Update {
        target_id: i64,
        new_content: String,
        additional_source_ids: Vec<i64>,
        confidence: f32,
    },
}

/// Result of a single consolidation sweep cycle.
#[derive(Debug, Default)]
pub struct ConsolidationResult {
    pub merges: u32,
    pub updates: u32,
    /// Ops skipped because their confidence was below the threshold.
    pub skipped: u32,
}

pub use zeph_common::config::memory::ConsolidationConfig;

/// Start the background consolidation loop.
///
/// Each sweep cycle:
/// 1. Fetches all conversations with unconsolidated messages.
/// 2. For each conversation, loads a batch of unconsolidated messages.
/// 3. Embeds candidates and clusters near-duplicates (cosine similarity >= threshold).
/// 4. For each cluster with >= 2 messages, calls the LLM to produce a merged fact.
/// 5. Applies accepted merges inside transactions.
///
/// The loop exits immediately if `config.enabled = false`.
///
/// Database and LLM errors are logged but do not stop the loop.
#[tracing::instrument(name = "memory.consolidation.start_loop", skip_all)]
pub async fn start_consolidation_loop(
    store: Arc<SqliteStore>,
    provider: AnyProvider,
    config: ConsolidationConfig,
    cancel: CancellationToken,
) {
    if !config.enabled {
        tracing::debug!("consolidation disabled (consolidation.enabled = false)");
        return;
    }

    let mut ticker = tokio::time::interval(Duration::from_secs(config.sweep_interval_secs));
    // Skip the first immediate tick to avoid running at startup.
    ticker.tick().await;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                tracing::debug!("consolidation loop shutting down");
                return;
            }
            _ = ticker.tick() => {}
        }

        tracing::debug!("consolidation: starting sweep");
        let start = std::time::Instant::now();

        let result = run_consolidation_sweep(&store, &provider, &config).await;
        let elapsed_ms = start.elapsed().as_millis();

        match result {
            Ok(r) => {
                if r.skipped > 0 && r.merges + r.updates == 0 {
                    tracing::warn!(
                        skipped = r.skipped,
                        elapsed_ms,
                        "consolidation: all proposed ops below confidence threshold — \
                             consider lowering confidence_threshold or checking provider quality"
                    );
                } else {
                    tracing::info!(
                        merges = r.merges,
                        updates = r.updates,
                        skipped = r.skipped,
                        elapsed_ms,
                        "consolidation: sweep complete"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, elapsed_ms, "consolidation: sweep failed, will retry");
            }
        }
    }
}

/// Execute one full consolidation sweep cycle.
///
/// # Errors
///
/// Returns an error if a database query fails. LLM errors for individual clusters are
/// logged and skipped without propagating.
#[cfg_attr(
    feature = "profiling",
    tracing::instrument(name = "memory.consolidation_loop", skip_all)
)]
pub async fn run_consolidation_sweep(
    store: &SqliteStore,
    provider: &AnyProvider,
    config: &ConsolidationConfig,
) -> Result<ConsolidationResult, MemoryError> {
    let mut result = ConsolidationResult::default();

    let conv_ids = store.conversations_with_unconsolidated_messages().await?;

    for conv_id in conv_ids {
        process_conversation(store, provider, config, conv_id, &mut result).await?;
    }

    Ok(result)
}

/// Process one conversation in a consolidation sweep.
///
/// Loads candidates, embeds them, clusters by similarity, and applies topology ops.
/// Returns early (without error) if embeddings are unavailable or too few candidates exist.
#[tracing::instrument(name = "memory.consolidation.process_conversation", skip_all, fields(conv_id = %conv_id))]
async fn process_conversation(
    store: &SqliteStore,
    provider: &AnyProvider,
    config: &ConsolidationConfig,
    conv_id: crate::types::ConversationId,
    result: &mut ConsolidationResult,
) -> Result<(), MemoryError> {
    let candidates = store
        .find_unconsolidated_messages(conv_id, config.sweep_batch_size)
        .await?;

    if candidates.is_empty() {
        return Ok(());
    }

    if !provider.supports_embeddings() {
        return Ok(());
    }

    let embedded = embed_candidates(
        provider,
        &candidates,
        Duration::from_secs(config.embed_timeout_secs),
    )
    .await;

    if embedded.len() < 2 {
        return Ok(());
    }

    let clusters = cluster_by_similarity(&embedded, config.similarity_threshold);

    for cluster in clusters {
        if cluster.len() < 2 {
            continue;
        }
        apply_topology_op(store, provider, conv_id, cluster, config, result).await;
    }

    Ok(())
}

/// Maximum number of `embed()` calls run concurrently per sweep tick.
///
/// `candidates` can be as large as `ConsolidationConfig::sweep_batch_size` (default 500);
/// matches the bound used by `EntityResolver::resolve_batch` (`graph/resolver/mod.rs`).
const CONSOLIDATION_EMBED_CONCURRENCY: usize = 4;

/// Embed all consolidation candidates for a single conversation.
///
/// Runs embeds with bounded concurrency (see [`CONSOLIDATION_EMBED_CONCURRENCY`]).
/// Candidates that fail to embed are logged and dropped; they will be retried in a
/// future sweep cycle.
#[tracing::instrument(name = "memory.consolidation.embed_batch", skip_all, fields(count = candidates.len()))]
async fn embed_candidates(
    provider: &AnyProvider,
    candidates: &[(crate::types::MessageId, String)],
    embed_timeout: Duration,
) -> Vec<(i64, String, Vec<f32>)> {
    use futures::stream::{self, StreamExt as _};

    // Eagerly collected into an owned `Vec` (rather than streamed lazily over
    // `candidates.iter()`) so the resulting futures don't borrow `candidates` — otherwise
    // rustc's Send/HRTB inference for the opaque `async fn` type fails at distant call
    // sites that require a `'static + Send` future (e.g. `TaskSupervisor` factories).
    let futures: Vec<_> = candidates
        .iter()
        .enumerate()
        .map(|(idx, (id, content))| {
            let id = id.0;
            let content = content.clone();
            async move {
                let timeout_result =
                    tokio::time::timeout(embed_timeout, provider.embed(&content)).await;
                let embed_result = if let Ok(r) = timeout_result {
                    r
                } else {
                    tracing::warn!(
                        message_id = id,
                        "consolidation: embed timed out, skipping candidate"
                    );
                    Err(zeph_llm::LlmError::Timeout)
                };
                (idx, id, content, embed_result)
            }
        })
        .collect();

    // Indexed so results can be restored to input order after `buffer_unordered`,
    // matching `join_all`'s ordering guarantee (order affects cluster representative
    // selection in `cluster_by_similarity`).
    let mut results: Vec<Option<(i64, String, Vec<f32>)>> = vec![None; candidates.len()];

    let mut stream = stream::iter(futures).buffer_unordered(CONSOLIDATION_EMBED_CONCURRENCY);

    while let Some((idx, id, content, embed_result)) = stream.next().await {
        match embed_result {
            Ok(vec) => {
                if let Some(slot) = results.get_mut(idx) {
                    *slot = Some((id, content, vec));
                }
            }
            Err(e) => {
                tracing::warn!(
                    message_id = id,
                    error = %e,
                    "consolidation: failed to embed candidate, skipping"
                );
            }
        }
    }

    results.into_iter().flatten().collect()
}

/// Propose and apply a topology op for a single cluster of similar messages.
///
/// Asks the LLM to produce a `TopologyOp` for the cluster and, if accepted, applies it
/// via the store. Updates `result` counters in place; individual op failures are logged
/// and do not propagate.
#[tracing::instrument(name = "memory.consolidation.apply_topology_op", skip_all, fields(cluster_size = cluster.len()))]
async fn apply_topology_op(
    store: &SqliteStore,
    provider: &AnyProvider,
    conv_id: crate::types::ConversationId,
    cluster: Vec<(i64, String)>,
    config: &ConsolidationConfig,
    result: &mut ConsolidationResult,
) {
    let ops = propose_merge_op(provider, &cluster, config.llm_timeout_secs).await;
    match ops {
        None => {
            tracing::debug!(
                cluster_size = cluster.len(),
                "consolidation: LLM returned no op for cluster, skipping"
            );
        }
        Some(TopologyOp::Merge {
            source_ids,
            merged_content,
            confidence,
        }) => {
            let source_msg_ids: Vec<crate::types::MessageId> = source_ids
                .iter()
                .map(|&id| crate::types::MessageId(id))
                .collect();
            match store
                .apply_consolidation_merge(
                    conv_id,
                    "assistant",
                    &merged_content,
                    &source_msg_ids,
                    confidence,
                    config.confidence_threshold,
                )
                .await
            {
                Ok(true) => result.merges += 1,
                Ok(false) => result.skipped += 1,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        cluster_size = cluster.len(),
                        "consolidation: merge failed"
                    );
                }
            }
        }
        Some(TopologyOp::Update {
            target_id,
            new_content,
            additional_source_ids,
            confidence,
        }) => {
            let source_msg_ids: Vec<crate::types::MessageId> = additional_source_ids
                .iter()
                .map(|&id| crate::types::MessageId(id))
                .collect();
            match store
                .apply_consolidation_update(
                    crate::types::MessageId(target_id),
                    &new_content,
                    &source_msg_ids,
                    confidence,
                    config.confidence_threshold,
                )
                .await
            {
                Ok(true) => result.updates += 1,
                Ok(false) => result.skipped += 1,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        target_id,
                        "consolidation: update failed"
                    );
                }
            }
        }
    }
}

/// A cluster: (representative embedding, list of (id, content) members).
type Cluster = (Vec<f32>, Vec<(i64, String)>);

/// Cluster messages by cosine similarity using greedy nearest-neighbor.
///
/// Each message is assigned to the first existing cluster whose representative has
/// cosine similarity >= `threshold` with it, or starts a new cluster.
fn cluster_by_similarity(
    embedded: &[(i64, String, Vec<f32>)],
    threshold: f32,
) -> Vec<Vec<(i64, String)>> {
    let mut clusters: Vec<Cluster> = Vec::new();

    for (id, content, embedding) in embedded {
        let mut assigned = false;
        for (rep_emb, members) in &mut clusters {
            if cosine_similarity(embedding, rep_emb) >= threshold {
                members.push((*id, content.clone()));
                assigned = true;
                break;
            }
        }
        if !assigned {
            clusters.push((embedding.clone(), vec![(*id, content.clone())]));
        }
    }

    clusters.into_iter().map(|(_, members)| members).collect()
}

/// Ask the LLM to produce a `TopologyOp` for a cluster of similar messages.
///
/// Returns `None` if the LLM response cannot be parsed or if the LLM declines.
#[tracing::instrument(name = "memory.consolidation.propose_merge_llm", skip_all, fields(cluster_size = cluster.len()))]
async fn propose_merge_op(
    provider: &AnyProvider,
    cluster: &[(i64, String)],
    llm_timeout_secs: u64,
) -> Option<TopologyOp> {
    use zeph_llm::provider::{Message, Role};

    let entries: String = cluster
        .iter()
        .map(|(id, content)| format!("  [id={id}] {content}"))
        .collect::<Vec<_>>()
        .join("\n");

    let system_prompt = "You are a memory consolidation assistant. \
         Produce a single JSON object representing a consolidation operation.\n\
         Use this exact schema (choose either 'merge' or 'update'):\n\
         {\"op\":\"merge\",\"source_ids\":[<list of ids>],\"merged_content\":\"<combined fact>\",\"confidence\":<0.0-1.0>}\n\
         OR\n\
         {\"op\":\"update\",\"target_id\":<id>,\"new_content\":\"<updated fact>\",\"additional_source_ids\":[<ids>],\"confidence\":<0.0-1.0>}\n\
         Return ONLY the JSON object, no explanation.";

    let user_prompt = format!("Messages:\n{entries}");

    let messages = vec![
        Message::from_legacy(Role::System, system_prompt),
        Message::from_legacy(Role::User, &user_prompt),
    ];
    let text = match tokio::time::timeout(
        std::time::Duration::from_secs(llm_timeout_secs),
        provider.chat(&messages),
    )
    .await
    {
        Err(_elapsed) => {
            tracing::warn!(
                "consolidation: propose_merge_op LLM call timed out after {llm_timeout_secs}s"
            );
            return None;
        }
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "consolidation: LLM call failed");
            return None;
        }
    };

    // Try to parse from the first JSON object in the response.
    let json_slice = zeph_common::llm_response::extract_json_object_slice(&text)?;

    match serde_json::from_str::<TopologyOp>(json_slice) {
        Ok(op) => Some(op),
        Err(e) => {
            tracing::debug!(error = %e, response = %json_slice, "consolidation: failed to parse LLM response as TopologyOp");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_op_merge_serde_roundtrip() {
        let op = TopologyOp::Merge {
            source_ids: vec![1, 2, 3],
            merged_content: "Alice uses Rust and loves neovim".into(),
            confidence: 0.9,
        };
        let json = serde_json::to_string(&op).unwrap();
        let restored: TopologyOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, restored);
    }

    #[test]
    fn topology_op_update_serde_roundtrip() {
        let op = TopologyOp::Update {
            target_id: 5,
            new_content: "Alice prefers Rust over Python".into(),
            additional_source_ids: vec![6, 7],
            confidence: 0.85,
        };
        let json = serde_json::to_string(&op).unwrap();
        let restored: TopologyOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, restored);
    }

    #[test]
    fn cluster_by_similarity_groups_identical_embeddings() {
        // Two identical embeddings should cluster together.
        let emb = vec![1.0_f32, 0.0, 0.0];
        let entries = vec![
            (1i64, "msg1".into(), emb.clone()),
            (2i64, "msg2".into(), emb.clone()),
            (3i64, "orthogonal".into(), vec![0.0, 1.0, 0.0]),
        ];
        let clusters = cluster_by_similarity(&entries, 0.9);
        // msg1 and msg2 should be in the same cluster; orthogonal in its own.
        assert_eq!(clusters.len(), 2);
        let sizes: Vec<usize> = {
            let mut s: Vec<usize> = clusters.iter().map(Vec::len).collect();
            s.sort_unstable();
            s
        };
        assert_eq!(sizes, vec![1, 2]);
    }

    #[test]
    fn cluster_by_similarity_all_orthogonal_gives_singletons() {
        let entries = vec![
            (1i64, "a".into(), vec![1.0_f32, 0.0, 0.0]),
            (2i64, "b".into(), vec![0.0, 1.0, 0.0]),
            (3i64, "c".into(), vec![0.0, 0.0, 1.0]),
        ];
        let clusters = cluster_by_similarity(&entries, 0.9);
        assert_eq!(clusters.len(), 3);
        for c in &clusters {
            assert_eq!(c.len(), 1);
        }
    }

    #[tokio::test]
    async fn apply_consolidation_merge_inserts_and_marks_sources() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        let accepted = store
            .apply_consolidation_merge(
                conv_id,
                "assistant",
                "Alice uses and loves Rust",
                &[m1, m2],
                0.95,
                0.7,
            )
            .await
            .unwrap();
        assert!(
            accepted,
            "merge must be accepted when confidence >= threshold"
        );

        // Verify originals are now marked consolidated.
        let rows: Vec<(i64,)> = zeph_db::query_as(sql!(
            "SELECT consolidated FROM messages WHERE id IN (?, ?) ORDER BY id"
        ))
        .bind(m1)
        .bind(m2)
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 1, "source m1 must be marked consolidated");
        assert_eq!(rows[1].0, 1, "source m2 must be marked consolidated");

        // Verify join table has entries.
        let join_count: (i64,) = zeph_db::query_as(sql!(
            "SELECT COUNT(*) FROM memory_consolidation_sources WHERE source_id IN (?, ?)"
        ))
        .bind(m1)
        .bind(m2)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(join_count.0, 2, "both sources must appear in join table");
    }

    #[tokio::test]
    async fn apply_consolidation_merge_skips_below_threshold() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store.save_message(conv_id, "user", "foo").await.unwrap();
        let m2 = store.save_message(conv_id, "user", "bar").await.unwrap();

        let accepted = store
            .apply_consolidation_merge(conv_id, "assistant", "combined", &[m1, m2], 0.5, 0.7)
            .await
            .unwrap();
        assert!(
            !accepted,
            "merge must be skipped when confidence < threshold"
        );
    }

    #[tokio::test]
    async fn find_unconsolidated_messages_returns_originals_only() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store
            .save_message(conv_id, "user", "original 1")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "original 2")
            .await
            .unwrap();

        // Merge them so m1 and m2 become consolidated=1.
        store
            .apply_consolidation_merge(conv_id, "assistant", "merged", &[m1, m2], 0.9, 0.7)
            .await
            .unwrap();

        let remaining = store
            .find_unconsolidated_messages(conv_id, 100)
            .await
            .unwrap();
        // The consolidated product (consolidated=1) and originals (now consolidated=1) must not appear.
        for (id, _) in &remaining {
            assert!(
                *id != m1 && *id != m2,
                "consolidated originals must not appear in sweep candidates"
            );
        }
    }

    #[tokio::test]
    async fn find_consolidated_for_source_returns_consolidated_id() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store.save_message(conv_id, "user", "fact a").await.unwrap();
        let m2 = store.save_message(conv_id, "user", "fact b").await.unwrap();

        store
            .apply_consolidation_merge(conv_id, "assistant", "fact a and b", &[m1, m2], 0.9, 0.7)
            .await
            .unwrap();

        let found = store.find_consolidated_for_source(m1).await.unwrap();
        assert!(found.is_some(), "must find consolidated entry for m1");

        let not_found = store
            .find_consolidated_for_source(crate::types::MessageId(9999))
            .await
            .unwrap();
        assert!(
            not_found.is_none(),
            "must return None for unknown source_id"
        );
    }

    /// Sweep on an empty DB (no conversations) must return Ok with all-zero counters.
    #[test]
    fn consolidation_config_stores_custom_llm_timeout() {
        let cfg = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.75,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 99,
            embed_timeout_secs: 5,
        };
        assert_eq!(cfg.llm_timeout_secs, 99);
    }

    #[tokio::test]
    async fn run_consolidation_sweep_empty_db_returns_ok() {
        use std::sync::Arc;
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        use crate::store::SqliteStore;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let provider = AnyProvider::Mock(MockProvider::default());
        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.75,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let result = run_consolidation_sweep(&store, &provider, &config).await;
        let r = result.expect("sweep must not error on empty DB");
        assert_eq!(r.merges, 0);
        assert_eq!(r.updates, 0);
        assert_eq!(r.skipped, 0);
    }

    /// When provider does not support embeddings, sweep skips the conversation
    /// and returns with zero merges (no panic, no error).
    #[tokio::test]
    async fn run_consolidation_sweep_no_embedding_support_skips_gracefully() {
        use std::sync::Arc;
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        use crate::store::SqliteStore;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        // MockProvider default has supports_embeddings = false
        let provider = AnyProvider::Mock(MockProvider::default());
        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.75,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let result = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error when embeddings unsupported");
        assert_eq!(
            result.merges, 0,
            "no merges expected when embeddings unsupported"
        );
    }

    /// `apply_consolidation_merge` with empty source list returns false without writing anything.
    #[tokio::test]
    async fn apply_consolidation_merge_empty_sources_skipped() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let accepted = store
            .apply_consolidation_merge(conv_id, "assistant", "merged", &[], 0.95, 0.7)
            .await
            .unwrap();
        assert!(!accepted, "empty source list must be rejected");

        let count: (i64,) = zeph_db::query_as(sql!("SELECT COUNT(*) FROM messages"))
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(count.0, 0, "no rows must be written for empty source list");
    }

    /// `apply_consolidation_merge` at exactly the threshold boundary (confidence == threshold)
    /// must be accepted.
    #[tokio::test]
    async fn apply_consolidation_merge_at_exact_threshold_accepted() {
        use crate::store::SqliteStore;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store.save_message(conv_id, "user", "a").await.unwrap();
        let m2 = store.save_message(conv_id, "user", "b").await.unwrap();

        let threshold = 0.75_f32;
        let accepted = store
            .apply_consolidation_merge(
                conv_id,
                "assistant",
                "a and b",
                &[m1, m2],
                threshold,
                threshold,
            )
            .await
            .unwrap();
        assert!(
            accepted,
            "merge at exactly the confidence threshold must be accepted"
        );
    }

    /// #2359: transaction must be rolled back when the first INSERT fails
    /// (non-existent `conversation_id` violates FK on `messages.conversation_id`).
    /// After the error: `memory_consolidation_sources` has 0 rows,
    /// source messages remain consolidated = 0.
    #[tokio::test]
    async fn apply_consolidation_merge_rollback_on_mid_tx_error() {
        use crate::store::SqliteStore;
        use crate::types::ConversationId;
        let store = SqliteStore::new(":memory:").await.unwrap();
        let conv_id = store.create_conversation().await.unwrap();

        let m1 = store.save_message(conv_id, "user", "fact x").await.unwrap();
        let m2 = store.save_message(conv_id, "user", "fact y").await.unwrap();

        // Pass a non-existent conversation_id to trigger FK violation on the
        // INSERT INTO messages step, which is the first write inside the transaction.
        let bad_conv = ConversationId(99999);
        let result = store
            .apply_consolidation_merge(bad_conv, "assistant", "merged", &[m1, m2], 0.9, 0.7)
            .await;
        assert!(result.is_err(), "must return Err on FK violation");

        // The transaction must have been rolled back: no rows in the join table.
        let join_count: (i64,) =
            zeph_db::query_as(sql!("SELECT COUNT(*) FROM memory_consolidation_sources"))
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(join_count.0, 0, "join table must be empty after rollback");

        // Original messages must still be unconsolidated.
        let rows: Vec<(i64,)> = zeph_db::query_as(sql!(
            "SELECT consolidated FROM messages WHERE id IN (?, ?) ORDER BY id"
        ))
        .bind(m1)
        .bind(m2)
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 0, "m1 must remain consolidated=0 after rollback");
        assert_eq!(rows[1].0, 0, "m2 must remain consolidated=0 after rollback");
    }

    /// #2360: only 1 message in DB — `embedded.len()` < 2 guard fires, all counters stay 0.
    #[tokio::test]
    async fn run_consolidation_sweep_single_candidate_skips() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        store
            .save_message(conv_id, "user", "only one message")
            .await
            .unwrap();

        let mut mock = MockProvider::default();
        mock.supports_embeddings = true;
        mock.embedding = vec![1.0, 0.0, 0.0];
        let provider = AnyProvider::Mock(mock);

        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.7,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let r = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error with single candidate");
        assert_eq!(r.merges, 0);
        assert_eq!(r.updates, 0);
        assert_eq!(r.skipped, 0);
    }

    /// #2360: 2 messages + `MockProvider` returning merge op → assert `r.merges` == 1.
    #[tokio::test]
    async fn run_consolidation_sweep_merge_increments_counter() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        let m1 = store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        let merge_json = format!(
            r#"{{"op":"merge","source_ids":[{},{}],"merged_content":"Alice uses and loves Rust","confidence":0.95}}"#,
            m1.0, m2.0
        );
        let mut mock = MockProvider::with_responses(vec![merge_json]);
        mock.supports_embeddings = true;
        mock.embedding = vec![1.0, 0.0, 0.0];
        let provider = AnyProvider::Mock(mock);

        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.7,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let r = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error");
        assert_eq!(r.merges, 1, "exactly one merge must be counted");
        assert_eq!(r.updates, 0);
        assert_eq!(r.skipped, 0);
    }

    /// #2360: 2 messages + `MockProvider` returning update op → assert `r.updates` == 1.
    #[tokio::test]
    async fn run_consolidation_sweep_update_increments_counter() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        let m1 = store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        let update_json = format!(
            r#"{{"op":"update","target_id":{},"new_content":"Alice uses and loves Rust","additional_source_ids":[{}],"confidence":0.92}}"#,
            m1.0, m2.0
        );
        let mut mock = MockProvider::with_responses(vec![update_json]);
        mock.supports_embeddings = true;
        mock.embedding = vec![1.0, 0.0, 0.0];
        let provider = AnyProvider::Mock(mock);

        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.7,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let r = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error");
        assert_eq!(r.updates, 1, "exactly one update must be counted");
        assert_eq!(r.merges, 0);
        assert_eq!(r.skipped, 0);
    }

    /// #2360: `MockProvider` returns merge op with confidence 0.3, threshold is 0.7
    /// → the op is below threshold and `r.skipped` == 1.
    #[tokio::test]
    async fn run_consolidation_sweep_skipped_below_threshold() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        let m1 = store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        let low_confidence_json = format!(
            r#"{{"op":"merge","source_ids":[{},{}],"merged_content":"merged","confidence":0.3}}"#,
            m1.0, m2.0
        );
        let mut mock = MockProvider::with_responses(vec![low_confidence_json]);
        mock.supports_embeddings = true;
        mock.embedding = vec![1.0, 0.0, 0.0];
        let provider = AnyProvider::Mock(mock);

        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.7,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let r = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error");
        assert_eq!(r.skipped, 1, "low-confidence op must be counted as skipped");
        assert_eq!(r.merges, 0);
        assert_eq!(r.updates, 0);
    }

    /// #2360: after a successful update op, verify DB state:
    /// consolidated message is persisted, source messages are marked consolidated=1.
    #[tokio::test]
    async fn run_consolidation_sweep_update_db_state() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let store = Arc::new(SqliteStore::new(":memory:").await.unwrap());
        let conv_id = store.create_conversation().await.unwrap();
        let m1 = store
            .save_message(conv_id, "user", "Alice uses Rust")
            .await
            .unwrap();
        let m2 = store
            .save_message(conv_id, "user", "Alice loves Rust")
            .await
            .unwrap();

        let new_content = "Alice uses and loves Rust";
        let update_json = format!(
            r#"{{"op":"update","target_id":{},"new_content":"{new_content}","additional_source_ids":[{}],"confidence":0.90}}"#,
            m1.0, m2.0
        );
        let mut mock = MockProvider::with_responses(vec![update_json]);
        mock.supports_embeddings = true;
        mock.embedding = vec![1.0, 0.0, 0.0];
        let provider = AnyProvider::Mock(mock);

        let config = ConsolidationConfig {
            enabled: true,
            confidence_threshold: 0.7,
            sweep_interval_secs: 300,
            sweep_batch_size: 100,
            similarity_threshold: 0.85,
            llm_timeout_secs: 30,
            embed_timeout_secs: 5,
        };

        let r = run_consolidation_sweep(&store, &provider, &config)
            .await
            .expect("sweep must not error");
        assert_eq!(r.updates, 1);

        // Update is in-place: total row count must stay 2 (no new row inserted).
        let total: (i64,) = zeph_db::query_as(sql!("SELECT COUNT(*) FROM messages"))
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(total.0, 2, "update must not insert a new row");

        // The target row (m1) must have its content changed in-place.
        let target_row: (String, i64) = zeph_db::query_as(sql!(
            "SELECT content, consolidated FROM messages WHERE id = ?"
        ))
        .bind(m1)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            target_row.0, new_content,
            "target m1 content must be updated in-place"
        );
        assert_eq!(target_row.1, 1, "target m1 must be marked consolidated=1");

        // Verify source m2 is marked consolidated (m2 was the additional_source_id).
        let source_row: (i64,) =
            zeph_db::query_as(sql!("SELECT consolidated FROM messages WHERE id = ?"))
                .bind(m2)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(source_row.0, 1, "source m2 must be marked consolidated=1");
    }

    /// `embed()` timeout → candidates are dropped (fail-open), `embed_candidates` returns empty.
    #[tokio::test]
    async fn embed_candidates_timeout_drops_all_candidates() {
        tokio::time::pause();

        // Provider with very long embed delay — exceeds the 5s timeout.
        let slow = zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::default().with_embed_delay(10_000),
        );

        let candidates = vec![
            (crate::types::MessageId(1), "Alice uses Rust".to_owned()),
            (crate::types::MessageId(2), "Alice loves Rust".to_owned()),
        ];

        let fut = embed_candidates(&slow, &candidates, Duration::from_secs(5));
        let (result, ()) = tokio::join!(fut, async {
            tokio::time::advance(std::time::Duration::from_secs(6)).await;
        });

        assert!(
            result.is_empty(),
            "all candidates must be dropped on embed timeout, got {} entries",
            result.len()
        );
    }

    /// #5512: happy path (all embeds succeed) must return one entry per candidate,
    /// in input order, with matching id/content/vector — identical to the pre-fix
    /// `join_all` behavior.
    #[tokio::test]
    async fn embed_candidates_happy_path_preserves_order_and_results() {
        let provider = zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::default().with_embedding(vec![1.0, 0.0, 0.0]),
        );

        let candidates = vec![
            (crate::types::MessageId(1), "Alice uses Rust".to_owned()),
            (crate::types::MessageId(2), "Alice loves Rust".to_owned()),
            (crate::types::MessageId(3), "Bob uses Python".to_owned()),
        ];

        let result = embed_candidates(&provider, &candidates, Duration::from_secs(5)).await;

        assert_eq!(result.len(), 3);
        for ((expected_id, expected_content), (id, content, vec)) in
            candidates.iter().zip(result.iter())
        {
            assert_eq!(*id, expected_id.0);
            assert_eq!(content, expected_content);
            assert_eq!(vec, &vec![1.0, 0.0, 0.0]);
        }
    }

    /// #5512: a batch larger than `CONSOLIDATION_EMBED_CONCURRENCY` must never drive more
    /// than that many concurrent `embed()` calls.
    #[tokio::test]
    async fn embed_candidates_bounds_concurrency() {
        let (mock, peak) = zeph_llm::mock::MockProvider::default()
            .with_embedding(vec![1.0, 0.0, 0.0])
            .with_embed_delay(20)
            .with_embed_concurrency_tracking();
        let provider = zeph_llm::any::AnyProvider::Mock(mock);

        let candidates: Vec<_> = (0..i64::try_from(CONSOLIDATION_EMBED_CONCURRENCY * 3).unwrap())
            .map(|i| (crate::types::MessageId(i), format!("content {i}")))
            .collect();

        let result = embed_candidates(&provider, &candidates, Duration::from_secs(5)).await;

        assert_eq!(result.len(), candidates.len());
        // Exact equality (not just `<=`) proves concurrency actually happened: with a batch
        // size that's an exact multiple of the bound and a uniform delay, the bound is always
        // reached. `<=` alone would still pass if `buffer_unordered` were ever reverted to
        // fully sequential execution (peak == 1).
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            CONSOLIDATION_EMBED_CONCURRENCY,
            "peak concurrent embed() calls must reach the {CONSOLIDATION_EMBED_CONCURRENCY} bound exactly"
        );
    }

    #[tokio::test]
    async fn propose_merge_op_inverted_braces_returns_none() {
        use zeph_llm::any::AnyProvider;
        use zeph_llm::mock::MockProvider;

        let provider = AnyProvider::Mock(MockProvider::with_responses(vec![
            "вердикт} нет {ответа".to_owned(),
        ]));
        let cluster = vec![(1_i64, "fact".to_owned())];
        assert!(propose_merge_op(&provider, &cluster, 30).await.is_none());
    }
}
