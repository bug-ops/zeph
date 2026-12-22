// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Core identifier and tier types used throughout `zeph-memory`.

/// Memory tier classification for the AOI four-layer architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MemoryTier {
    /// Current conversation window. Virtual tier — not stored in the DB.
    Working,
    /// Session-bound messages. Default tier for all persisted messages.
    Episodic,
    /// Cross-session distilled facts. Promoted from Episodic when a fact
    /// appears in `promotion_min_sessions`+ distinct sessions.
    Semantic,
    /// Long-lived user attributes (preferences, domain knowledge, working style).
    /// Extracted from conversation history and injected into context (#2461).
    Persona,
}

impl MemoryTier {
    /// Return the canonical lowercase string representation.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_memory::MemoryTier;
    ///
    /// assert_eq!(MemoryTier::Episodic.as_str(), "episodic");
    /// assert_eq!(MemoryTier::Semantic.as_str(), "semantic");
    /// ```
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Episodic => "episodic",
            Self::Semantic => "semantic",
            Self::Persona => "persona",
        }
    }
}

impl std::fmt::Display for MemoryTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}

impl std::str::FromStr for MemoryTier {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "working" => Ok(Self::Working),
            "episodic" => Ok(Self::Episodic),
            "semantic" => Ok(Self::Semantic),
            "persona" => Ok(Self::Persona),
            other => Err(format!("unknown memory tier: {other}")),
        }
    }
}

/// Strongly typed wrapper for conversation row IDs.
///
/// Wraps the `SQLite` `conversations.id` integer primary key to prevent accidental
/// confusion with [`MessageId`] or [`MemSceneId`] values.
///
/// # Examples
///
/// ```
/// use zeph_memory::ConversationId;
///
/// let id = ConversationId(42);
/// assert_eq!(id.to_string(), "42");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
#[serde(transparent)]
pub struct ConversationId(pub i64);

impl std::fmt::Display for ConversationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for message row IDs.
///
/// Wraps the `SQLite` `messages.id` integer primary key to prevent confusion
/// with [`ConversationId`] or [`MemSceneId`] values.
///
/// # Examples
///
/// ```
/// use zeph_memory::MessageId;
///
/// let id = MessageId(7);
/// assert_eq!(id.to_string(), "7");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct MessageId(pub i64);

/// Strongly typed wrapper for `mem_scene` row IDs.
///
/// Wraps the `SQLite` `mem_scenes.id` integer primary key. Used by the scene
/// consolidation subsystem to identify distinct conversational scenes.
///
/// # Examples
///
/// ```
/// use zeph_memory::MemSceneId;
///
/// let id = MemSceneId(3);
/// assert_eq!(id.to_string(), "3");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct MemSceneId(pub i64);

impl std::fmt::Display for MemSceneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `experience_nodes.id` row IDs.
///
/// Prevents accidental confusion with [`EntityId`], [`ConversationId`], or [`MessageId`]
/// at experience-memory API boundaries.
///
/// # Examples
///
/// ```
/// use zeph_memory::ExperienceId;
///
/// let id = ExperienceId(10);
/// assert_eq!(id.to_string(), "10");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
pub struct ExperienceId(pub i64);

impl std::fmt::Display for ExperienceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `graph_entities.id` row IDs.
///
/// Prevents confusion with [`ExperienceId`] or other integer IDs at graph-store
/// API boundaries. The field is private so ids cannot be built from arbitrary integers;
/// they come from the store (`sqlx` decoding) or from `serde` deserialization. Because
/// `Deserialize` is a public path the id is not unforgeable, only not accidentally constructible.
///
/// # Examples
///
/// ```
/// use zeph_memory::EntityId;
///
/// let id: EntityId = serde_json::from_str("5").unwrap();
/// assert_eq!(id.get(), 5);
/// assert_eq!(id.to_string(), "5");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
pub struct EntityId(i64);

impl EntityId {
    /// The raw `graph_entities.id` value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    /// Decode an id from a `Qdrant` payload value; `None` when it is not an integer.
    pub(crate) fn from_payload(value: &serde_json::Value) -> Option<Self> {
        serde::Deserialize::deserialize(value).ok()
    }

    /// Wrap a raw id in test fixtures.
    #[cfg(test)]
    pub(crate) const fn for_test(raw: i64) -> Self {
        Self(raw)
    }
}

impl std::fmt::Display for EntityId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `graph_edges.id` row IDs.
///
/// Distinguishes edge ids from [`EntityId`] and other integer ids at graph-store API
/// boundaries (supersede chains, reinforcement, trust merges). The wrapper carries no value
/// invariant; it only keeps id kinds from being swapped. The store mints ids from database
/// rows; [`EdgeId::new`] wraps a known raw row id (e.g. in test fixtures).
///
/// # Examples
///
/// ```
/// use zeph_memory::EdgeId;
///
/// let id = EdgeId::new(7);
/// assert_eq!(id.get(), 7);
/// assert_eq!(id.to_string(), "7");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
pub struct EdgeId(pub(crate) i64);

impl EdgeId {
    /// Wrap a raw `graph_edges.id` value.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// The raw `graph_edges.id` value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for EdgeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `graph_episodes.id` row IDs.
///
/// Keeps episode ids from being mixed with [`EntityId`], [`CommunityId`] or
/// [`ConversationId`] at graph-store API boundaries.
///
/// # Examples
///
/// ```
/// use zeph_memory::EpisodeId;
///
/// let id = EpisodeId::new(3);
/// assert_eq!(id.get(), 3);
/// assert_eq!(id.to_string(), "3");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
#[serde(transparent)]
pub struct EpisodeId(pub(crate) i64);

impl EpisodeId {
    /// Wrap a raw `graph_episodes.id` value.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// The raw `graph_episodes.id` value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for EpisodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `graph_communities.id` row IDs.
///
/// Keeps community ids from being mixed with [`EntityId`] or [`EpisodeId`] at graph-store
/// API boundaries.
///
/// # Examples
///
/// ```
/// use zeph_memory::CommunityId;
///
/// let id = CommunityId::new(5);
/// assert_eq!(id.get(), 5);
/// assert_eq!(id.to_string(), "5");
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(transparent)]
#[serde(transparent)]
pub struct CommunityId(pub(crate) i64);

impl CommunityId {
    /// Wrap a raw `graph_communities.id` value.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// The raw `graph_communities.id` value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for CommunityId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Strongly typed wrapper for `implicit_conflict_candidates.id` row IDs.
///
/// Keeps candidate ids from being mixed with [`EdgeId`] or [`EntityId`]. The field is private;
/// ids come from the store through `sqlx` decoding.
///
/// # Examples
///
/// ```
/// use zeph_memory::CandidateId;
///
/// fn raw(id: CandidateId) -> i64 {
///     id.get()
/// }
/// # let _ = raw;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct CandidateId(i64);

impl CandidateId {
    /// The raw `implicit_conflict_candidates.id` value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for CandidateId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Discriminates which subsystem produced a [`UsageRecord`] row (issue #6549).
///
/// `Conversation` rows link to a persisted `messages.id` via [`UsageRecord::message_id`];
/// the other variants are background or orchestration calls that never produce a
/// conversational `Message`, so `message_id` stays `None` on those rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageSource {
    /// A turn-loop LLM call tied to a persisted assistant message.
    Conversation,
    /// A scheduler/orchestration planner LLM call (`plan.rs`).
    Planner,
    /// A scheduler/orchestration aggregator LLM call (`plan.rs`).
    Aggregator,
    /// A verifier-ensemble member LLM call (`scheduler_loop.rs`).
    EnsembleMember,
    /// A call made to shrink or describe the context: history summaries, tool-pair summaries,
    /// goal extraction and the compaction probe.
    Compaction,
    /// A call that summarizes the session while the agent shuts down: the shutdown summary and
    /// the session digest.
    ShutdownSummary,
    /// Orchestration work outside planning and aggregation: inline sub-tasks, plan and task
    /// verification, predicate evaluation and topology classification.
    Orchestration,
    /// Work done beside the turn on behalf of a subsystem: memory extraction and maintenance,
    /// skill learning, quality checks, security checks and sub-agents.
    Background,
}

impl UsageSource {
    /// Return the canonical string stored in the `usage_records.source` column.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_memory::UsageSource;
    ///
    /// assert_eq!(UsageSource::Conversation.as_str(), "conversation");
    /// ```
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Planner => "planner",
            Self::Aggregator => "aggregator",
            Self::EnsembleMember => "ensemble_member",
            Self::Compaction => "compaction",
            Self::ShutdownSummary => "shutdown_summary",
            Self::Orchestration => "orchestration",
            Self::Background => "background",
        }
    }
}

impl std::fmt::Display for UsageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}

impl std::str::FromStr for UsageSource {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "conversation" => Ok(Self::Conversation),
            "planner" => Ok(Self::Planner),
            "aggregator" => Ok(Self::Aggregator),
            "ensemble_member" => Ok(Self::EnsembleMember),
            "compaction" => Ok(Self::Compaction),
            "shutdown_summary" => Ok(Self::ShutdownSummary),
            "orchestration" => Ok(Self::Orchestration),
            "background" => Ok(Self::Background),
            other => Err(format!("unknown usage source: {other}")),
        }
    }
}

/// A durable per-LLM-call usage/cost/latency record (issue #6549, per-message usage tracking).
///
/// Written alongside every production call site that feeds `CostTracker::record_usage`
/// (the turn loop, planner, aggregator, and ensemble-member paths) so the sum of a UTC
/// day's rows reconciles with `CostTracker::current_spend()`. `message_id`/`conversation_id`
/// are `None` for background/orchestration rows (every [`UsageSource`] but
/// [`UsageSource::Conversation`]) that have no persisted conversational `Message`.
///
/// # Examples
///
/// ```
/// use zeph_common::money::Cents;
/// use zeph_llm::provider::TokenUsage;
/// use zeph_memory::{UsageRecord, UsageSource};
///
/// let record = UsageRecord {
///     message_id: None,
///     conversation_id: None,
///     source: UsageSource::Planner,
///     provider_name: "quality".to_string(),
///     model_name: "claude-sonnet-5".to_string(),
///     usage: TokenUsage { input: 100, output: 50, ..TokenUsage::default() },
///     reasoning_tokens: None,
///     cost_cents: Cents::new(0.05),
///     latency_ms: 800,
///     ttft_ms: None,
///     tokens_per_sec: None,
/// };
/// assert_eq!(record.source.as_str(), "planner");
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    /// `Some` for conversational turn rows; `None` for background/orchestration rows.
    pub message_id: Option<MessageId>,
    /// `Some` whenever the conversation is known at write time; `None` for rows written
    /// outside any conversation context (e.g. a scheduled task with no active turn).
    pub conversation_id: Option<ConversationId>,
    /// Which subsystem produced this row.
    pub source: UsageSource,
    /// The `[[llm.providers]]` entry name that served the call.
    pub provider_name: String,
    /// The model identifier used for the call.
    pub model_name: String,
    /// Token counters for the call (auxiliary usage already folded in).
    pub usage: zeph_llm::provider::TokenUsage,
    /// Subset of `usage.output` (`OpenAI` o-series only). `None` when the provider does
    /// not report reasoning tokens separately.
    pub reasoning_tokens: Option<u64>,
    /// Cost in cents, computed by `CostTracker::price_of` — the same pricing source of
    /// truth used by the live daily-budget aggregate.
    pub cost_cents: zeph_common::money::Cents,
    /// Full call latency (request send to response fully received); always populated.
    pub latency_ms: u64,
    /// True time-to-first-token when the call streamed (currently: the speculative-decoding
    /// path only), or a time-to-first-byte proxy otherwise. `None` only for the in-process
    /// Candle backend.
    pub ttft_ms: Option<u64>,
    /// Derived throughput: `usage.output / ((latency_ms - ttft_ms) / 1000)`. `None`
    /// unless both `ttft_ms` and a positive generation window are available.
    pub tokens_per_sec: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_tier_round_trip() {
        for tier in [
            MemoryTier::Working,
            MemoryTier::Episodic,
            MemoryTier::Semantic,
            MemoryTier::Persona,
        ] {
            let s = tier.as_str();
            let parsed: MemoryTier = s.parse().expect("should parse");
            assert_eq!(parsed, tier);
            assert_eq!(format!("{tier}"), s);
        }
    }

    #[test]
    fn memory_tier_unknown_string_errors() {
        assert!("unknown".parse::<MemoryTier>().is_err());
    }

    /// Locks in the `f.pad` fix (#6066): `f.write_str` ignores width/fill/align flags.
    /// `f.pad` must reproduce the same padding a plain `&str` would get under an
    /// identical width specifier.
    #[test]
    fn memory_tier_display_respects_width() {
        assert_eq!(
            format!("{:<10}", MemoryTier::Working),
            format!("{:<10}", "working")
        );
        assert_eq!(
            format!("{:>10}", MemoryTier::Semantic),
            format!("{:>10}", "semantic")
        );
    }

    #[test]
    fn memory_tier_serde_round_trip() {
        let json = serde_json::to_string(&MemoryTier::Semantic).unwrap();
        assert_eq!(json, "\"semantic\"");
        let parsed: MemoryTier = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, MemoryTier::Semantic);
    }

    #[test]
    fn conversation_id_display() {
        let id = ConversationId(42);
        assert_eq!(format!("{id}"), "42");
    }

    #[test]
    fn message_id_display() {
        let id = MessageId(7);
        assert_eq!(format!("{id}"), "7");
    }

    #[test]
    fn conversation_id_eq() {
        assert_eq!(ConversationId(1), ConversationId(1));
        assert_ne!(ConversationId(1), ConversationId(2));
    }

    #[test]
    fn message_id_copy() {
        let id = MessageId(5);
        let copied = id;
        assert_eq!(id, copied);
    }

    #[test]
    fn experience_id_display() {
        let id = ExperienceId(10);
        assert_eq!(format!("{id}"), "10");
    }

    #[test]
    fn entity_id_display() {
        let id = EntityId(5);
        assert_eq!(format!("{id}"), "5");
    }

    #[test]
    fn experience_id_ord() {
        assert!(ExperienceId(1) < ExperienceId(2));
        assert_eq!(ExperienceId(3), ExperienceId(3));
    }

    #[test]
    fn entity_id_hash() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(EntityId(1));
        set.insert(EntityId(2));
        set.insert(EntityId(1));
        assert_eq!(set.len(), 2);
    }
}
