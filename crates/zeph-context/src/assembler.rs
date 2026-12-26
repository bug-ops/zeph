// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stateless context assembler.
//!
//! [`ContextAssembler`] gathers all memory-sourced context for a single agent turn by running
//! all async fetch operations concurrently. It takes only borrowed references via
//! [`ContextAssemblyInput`] and returns a [`PreparedContext`] ready for injection.
//!
//! Invariants:
//! - No `Agent` field mutations inside `gather()`.
//! - No channel communication inside `gather()`.
//! - All `send_status` calls remain in `Agent::prepare_context`.
//! - `session_digest` is cached (not async) and stays in `Agent::apply_prepared_context`.

use std::future::Future;
use std::pin::Pin;

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;

use zeph_common::memory::{
    AsyncMemoryRouter, CompressionLevel, FunctionalType, GraphRecallParams, TokenCounting,
};
use zeph_llm::provider::{Message, MessageMetadata, MessagePart, Role};

use crate::budget::{AllocationMode, BudgetAllocation, ContextBudget};
use crate::error::AssemblerError;
use crate::input::{ContextAssemblyInput, ItemKeys};
use crate::slot::ContextSlot;

/// Map a slice of active compression levels to per-tier boolean flags.
///
/// Returns `(episodic_active, procedural_active, declarative_active)`.
///
/// An empty slice means "no tier filtering": all three flags are `true`. This is the defensive
/// default — passing an empty slice preserves legacy behaviour instead of silently suppressing
/// all memory recall.
pub(crate) fn levels_to_flags(levels: &[CompressionLevel]) -> (bool, bool, bool) {
    if levels.is_empty() {
        return (true, true, true);
    }
    let episodic = levels.contains(&CompressionLevel::Episodic);
    let procedural = levels.contains(&CompressionLevel::Procedural);
    let declarative = levels.contains(&CompressionLevel::Declarative);
    (episodic, procedural, declarative)
}

/// Whether `t` is in the active `FunctionalType` set (spec 004-16, `MemGuard` type-aware retrieval,
/// #6086).
///
/// An empty `active` slice means "no type filtering": every type is active. This mirrors
/// [`levels_to_flags`]'s empty-slice-is-permissive default and is what makes both
/// `type_aware_compose.enabled = false` and `default_compose_types = []` resolve to today's
/// unfiltered composition — `zeph-agent-context` maps both cases to an empty slice, so this
/// function only needs one code path to be behavior-preserving for either.
pub(crate) fn type_active(active: &[FunctionalType], t: FunctionalType) -> bool {
    active.is_empty() || active.contains(&t)
}

/// Prefix for past-session summary injections.
pub const SUMMARY_PREFIX: &str = "[conversation summaries]\n";
/// Prefix for cross-session context injections.
pub const CROSS_SESSION_PREFIX: &str = "[cross-session context]\n";
/// Prefix for semantic recall injections.
pub const RECALL_PREFIX: &str = "[semantic recall]\n";
/// Prefix for past-correction injections.
pub const CORRECTIONS_PREFIX: &str = "[past corrections]\n";
/// Prefix for document RAG injections.
pub const DOCUMENT_RAG_PREFIX: &str = "## Relevant documents\n";
/// Prefix for knowledge graph fact injections.
pub const GRAPH_FACTS_PREFIX: &str = "[known facts]\n";

/// Timeout for a single per-source fetch call during context assembly.
///
/// Bounds every per-source memory fetch (persona, trajectory, tree, summaries, cross-session,
/// document RAG, semantic recall, corrections, reasoning strategies) and the code-index RAG
/// fetch (`IndexAccess::fetch_code_rag`) so one stalled backend degrades only its own
/// [`ContextSlot`] instead of the whole [`ContextAssembler::gather`] pass. Mirrors the default
/// used for graph spreading-activation recall (`SpreadingActivationConfig::recall_timeout_ms`).
const MEMORY_FETCH_TIMEOUT_MS: u64 = 1000;

/// Result of one context-assembly pass.
///
/// All source fields are `Option` — `None` means disabled, empty, or budget-exhausted.
/// `session_digest` is excluded: it is a cached value injected by `Agent::apply_prepared_context`.
#[derive(Default)]
pub struct PreparedContext {
    /// Knowledge graph fact recall.
    pub graph_facts: Option<Message>,
    /// Document RAG context.
    pub doc_rag: Option<Message>,
    /// Past user corrections.
    pub corrections: Option<Message>,
    /// Semantic recall results.
    pub recall: Option<Message>,
    /// Top-1 similarity score from semantic recall.
    pub recall_confidence: Option<f32>,
    /// Cross-session memory context.
    pub cross_session: Option<Message>,
    /// Past-conversation summaries.
    pub summaries: Option<Message>,
    /// Code-index RAG context (repo map or file context).
    pub code_context: Option<String>,
    /// Persona memory facts.
    pub persona_facts: Option<Message>,
    /// Trajectory hints.
    pub trajectory_hints: Option<Message>,
    /// `TiMem` tree memory summary.
    pub tree_memory: Option<Message>,
    /// Distilled reasoning strategies from the `ReasoningBank` (#3343).
    pub reasoning_hints: Option<Message>,
    /// Whether the memory-first context strategy is active for this turn.
    pub memory_first: bool,
    /// Token budget for recent conversation history (passed to trim step in apply).
    pub recent_history_budget: usize,
    /// Background tasks spawned during context assembly that must be tracked to completion.
    ///
    /// Callers are responsible for awaiting or aborting these handles at an appropriate boundary
    /// (e.g., turn end). See async discipline rule: fire-and-forget tasks MUST be tracked.
    pub background_tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Stateless coordinator for parallel context fetching.
///
/// All logic is in [`ContextAssembler::gather`]. No state is stored on this type.
pub struct ContextAssembler;

type CtxFuture<'a> = Pin<Box<dyn Future<Output = Result<ContextSlot, AssemblerError>> + Send + 'a>>;

fn empty_prepared_context() -> PreparedContext {
    PreparedContext::default()
}

fn resolve_effective_strategy(
    memory: &crate::input::ContextMemoryView,
    sidequest_turn_counter: u64,
) -> zeph_config::ContextStrategy {
    match memory.context_strategy {
        zeph_config::ContextStrategy::MemoryFirst => zeph_config::ContextStrategy::MemoryFirst,
        zeph_config::ContextStrategy::Adaptive => {
            if sidequest_turn_counter >= u64::from(memory.crossover_turn_threshold) {
                zeph_config::ContextStrategy::MemoryFirst
            } else {
                zeph_config::ContextStrategy::FullHistory
            }
        }
        _ => zeph_config::ContextStrategy::FullHistory,
    }
}

fn correction_params(cfg: Option<&crate::input::CorrectionConfig>) -> (usize, f32) {
    cfg.filter(|c| c.correction_detection)
        .map_or((3, 0.75), |c| {
            (
                c.correction_recall_limit as usize,
                c.correction_min_similarity,
            )
        })
}

/// Schedules all enabled context fetchers and returns them as a set of concurrent futures.
///
/// `router_ref` borrows from `router`, which is a local owned by `gather`. Using a separate
/// lifetime `'r` for `router_ref` avoids tying it to `'a` (the input lifetime), which would
/// require `router` to outlive `input`. Per-slot budgets are read from `alloc`, borrowed for
/// `'r` from the caller's local `BudgetAllocation`, rather than passed as five individually
/// ordered `usize` parameters — this removes the risk of an undetected argument-order swap
/// between same-typed budget fields (#6573).
#[derive(Clone, Copy)]
struct FetchScheduleContext<'r> {
    memory: &'r crate::input::ContextMemoryView,
    tc: &'r dyn TokenCounting,
    query: &'r str,
    scrub: fn(&str) -> std::borrow::Cow<'_, str>,
    index: Option<&'r dyn crate::input::IndexAccess>,
    router_ref: &'r dyn AsyncMemoryRouter,
    alloc: &'r BudgetAllocation,
    recall_limit: usize,
    min_sim: f32,
    active_levels: &'r [CompressionLevel],
    active_types: &'r [FunctionalType],
}

#[expect(
    clippy::too_many_lines,
    reason = "schedule_context_fetchers keeps ordered steps together because they share state and control flow"
)]
fn schedule_context_fetchers<'r>(
    context: FetchScheduleContext<'r>,
) -> FuturesUnordered<CtxFuture<'r>> {
    let FetchScheduleContext {
        memory,
        tc,
        query,
        scrub,
        index,
        router_ref,
        alloc,
        recall_limit,
        min_sim,
        active_levels,
        active_types,
    } = context;
    // episodic_active gates summaries + cross-session + recall + doc_rag together at the
    // compression-tier level. If future RetrievalPolicy variants ever drop Episodic, the cheap
    // summary fetchers will be silently disabled — split into raw vs compressed sub-tiers
    // (#3455 follow-up; unrelated to the FunctionalType gate below).
    //
    // The semantic-recall vs document-RAG bundling that this TODO originally flagged has been
    // split (#6086, spec 004-16 N2): the FunctionalType::Episodic gate below applies only to the
    // semantic-recall push, so doc_rag stays scheduled whenever `episodic_active` is true
    // regardless of whether Episodic is in the active functional-type set.
    let (episodic_active, procedural_active, declarative_active) = levels_to_flags(active_levels);

    let fetchers: FuturesUnordered<CtxFuture<'r>> = FuturesUnordered::new();

    if episodic_active
        && alloc.summaries > 0
        && type_active(active_types, FunctionalType::CrossSessionSummary)
    {
        fetchers.push(Box::pin(async move {
            fetch_summaries(memory, alloc.summaries, tc)
                .await
                .map(ContextSlot::Summaries)
        }));
    }
    if episodic_active
        && alloc.cross_session > 0
        && type_active(active_types, FunctionalType::CrossSessionSummary)
    {
        fetchers.push(Box::pin(async move {
            fetch_cross_session(memory, query, alloc.cross_session, tc)
                .await
                .map(ContextSlot::CrossSession)
        }));
    }
    if episodic_active
        && alloc.semantic_recall > 0
        && type_active(active_types, FunctionalType::Episodic)
    {
        fetchers.push(Box::pin(async move {
            fetch_semantic_recall(memory, query, alloc.semantic_recall, tc, Some(router_ref))
                .await
                .map(|(msg, score)| ContextSlot::SemanticRecall(msg, score))
        }));
    }
    // Document RAG is not yet a gated FunctionalType (spec 004-16 §4: v2 extension) — it stays
    // always-composed within its existing `episodic_active` activity gate, independent of
    // whether FunctionalType::Episodic is in the active set (N2: must not be silently disabled
    // by the Episodic gate above).
    if episodic_active && alloc.semantic_recall > 0 {
        fetchers.push(Box::pin(async move {
            fetch_document_rag(memory, query, alloc.semantic_recall, tc)
                .await
                .map(ContextSlot::DocumentRag)
        }));
    }
    // Corrections are safety-critical and never budget-gated, tier-gated, or type-gated.
    fetchers.push(Box::pin(async move {
        fetch_corrections(memory, query, recall_limit, min_sim, scrub)
            .await
            .map(ContextSlot::Corrections)
    }));
    // Code RAG is request-driven, not memory-tier; exempt from tier and type filtering.
    if alloc.code_context > 0
        && let Some(idx) = index
    {
        fetchers.push(Box::pin(async move {
            let result: Result<Option<String>, AssemblerError> = if let Ok(r) =
                tokio::time::timeout(
                    std::time::Duration::from_millis(MEMORY_FETCH_TIMEOUT_MS),
                    idx.fetch_code_rag(query, alloc.code_context),
                )
                .await
            {
                r
            } else {
                tracing::warn!("code RAG fetch timed out ({MEMORY_FETCH_TIMEOUT_MS}ms)");
                Ok(None)
            };
            result
                .map(|text| text.filter(|t| memory.item_keys.admit("code", t)))
                .map(ContextSlot::CodeContext)
        }));
    }
    if declarative_active
        && alloc.graph_facts > 0
        && type_active(active_types, FunctionalType::GraphFact)
    {
        fetchers.push(Box::pin(async move {
            fetch_graph_facts(memory, query, alloc.graph_facts, tc)
                .await
                .map(ContextSlot::GraphFacts)
        }));
    }
    if declarative_active
        && memory.persona_config.context_budget_tokens > 0
        && type_active(active_types, FunctionalType::UserFact)
    {
        fetchers.push(Box::pin(async move {
            let persona_budget = memory.persona_config.context_budget_tokens;
            fetch_persona_facts(memory, persona_budget, tc)
                .await
                .map(ContextSlot::PersonaFacts)
        }));
    }
    // Trajectory hints are not yet a gated FunctionalType (spec 004-16 §4: v2 extension) — stays
    // always-composed within its existing `procedural_active` activity gate.
    if procedural_active && memory.trajectory_config.context_budget_tokens > 0 {
        fetchers.push(Box::pin(async move {
            let tbudget = memory.trajectory_config.context_budget_tokens;
            fetch_trajectory_hints(memory, tbudget, tc)
                .await
                .map(ContextSlot::TrajectoryHints)
        }));
    }
    // Tree memory is not yet a gated FunctionalType (spec 004-16 §4: v2 extension) — stays
    // always-composed within its existing `declarative_active` activity gate.
    if declarative_active && memory.tree_config.context_budget_tokens > 0 {
        fetchers.push(Box::pin(async move {
            let tbudget = memory.tree_config.context_budget_tokens;
            fetch_tree_memory(memory, tbudget, tc)
                .await
                .map(ContextSlot::TreeMemory)
        }));
    }
    if procedural_active
        && memory.reasoning_config.enabled
        && memory.reasoning_config.context_budget_tokens > 0
        && type_active(active_types, FunctionalType::ReasoningStrategy)
    {
        fetchers.push(Box::pin(async move {
            let rbudget = memory.reasoning_config.context_budget_tokens;
            let top_k = memory.reasoning_config.top_k;
            fetch_reasoning_strategies(memory, query, rbudget, top_k, tc)
                .await
                .map(|(msg, handle)| ContextSlot::ReasoningStrategies(msg, handle))
        }));
    }

    fetchers
}

async fn drive_fetchers(
    mut fetchers: FuturesUnordered<CtxFuture<'_>>,
    prepared: &mut PreparedContext,
) -> Result<(), AssemblerError> {
    while let Some(result) = fetchers.next().await {
        match result {
            Ok(slot) => match slot {
                ContextSlot::Summaries(msg) => prepared.summaries = msg,
                ContextSlot::CrossSession(msg) => prepared.cross_session = msg,
                ContextSlot::SemanticRecall(msg, score) => {
                    prepared.recall = msg;
                    prepared.recall_confidence = score;
                }
                ContextSlot::DocumentRag(msg) => prepared.doc_rag = msg,
                ContextSlot::Corrections(msg) => prepared.corrections = msg,
                ContextSlot::CodeContext(text) => prepared.code_context = text,
                ContextSlot::GraphFacts(msg) => prepared.graph_facts = msg,
                ContextSlot::PersonaFacts(msg) => prepared.persona_facts = msg,
                ContextSlot::TrajectoryHints(msg) => prepared.trajectory_hints = msg,
                ContextSlot::TreeMemory(msg) => prepared.tree_memory = msg,
                ContextSlot::ReasoningStrategies(msg, handle) => {
                    prepared.reasoning_hints = msg;
                    if let Some(h) = handle {
                        prepared.background_tasks.push(h);
                    }
                }
            },
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Budget split and effective strategy of one turn, as returned by
/// [`ContextAssembler::allocation`].
///
/// The `append` layout reads `allocation.recent_history` to trim history to its budget before
/// the single retrieval fetch.
///
/// # Examples
///
/// ```
/// use zeph_context::assembler::TurnAllocation;
///
/// fn history_budget(turn: &TurnAllocation) -> usize {
///     turn.allocation.recent_history
/// }
/// ```
#[derive(Debug)]
pub struct TurnAllocation {
    /// Token split across the context sources.
    pub allocation: BudgetAllocation,
    /// Whether the effective strategy is `MemoryFirst` for this turn.
    pub memory_first: bool,
}

impl ContextAssembler {
    /// Compute the per-turn budget split and the effective context strategy.
    ///
    /// Pure: depends on the system prompt (first message), skills prompt, session digest and
    /// strategy, never on history length or retrieval results. Callers that must trim history
    /// before fetching (the `append` layout) use it to learn `recent_history` up front;
    /// [`ContextAssembler::gather`] calls it internally, so both always agree.
    ///
    /// # Examples
    ///
    /// ```
    /// # use zeph_config::{
    /// #     ContextStrategy, DocumentConfig, GraphConfig, MemCotConfig, PersonaConfig,
    /// #     ReasoningConfig, TrajectoryConfig, TreeConfig,
    /// # };
    /// # use zeph_context::budget::{AllocationMode, ContextBudget};
    /// # use zeph_context::assembler::ContextAssembler;
    /// # use zeph_context::input::{ContextMemoryView, ItemKeys};
    /// # use zeph_llm::provider::{Message, Role};
    /// # struct Tc;
    /// # impl zeph_common::memory::TokenCounting for Tc {
    /// #     fn count_tokens(&self, t: &str) -> usize { t.split_whitespace().count() }
    /// #     fn count_tool_schema_tokens(&self, v: &serde_json::Value) -> usize { v.to_string().len() }
    /// # }
    /// # let memory = ContextMemoryView {
    /// #     memory: None,
    /// #     conversation_id: None,
    /// #     recall_limit: 10,
    /// #     cross_session_score_threshold: 0.5,
    /// #     context_strategy: ContextStrategy::default(),
    /// #     crossover_turn_threshold: 5,
    /// #     cached_session_digest: None,
    /// #     graph_config: GraphConfig::default(),
    /// #     document_config: DocumentConfig::default(),
    /// #     persona_config: PersonaConfig::default(),
    /// #     trajectory_config: TrajectoryConfig::default(),
    /// #     reasoning_config: ReasoningConfig::default(),
    /// #     memcot_config: MemCotConfig::default(),
    /// #     memcot_state: None,
    /// #     tree_config: TreeConfig::default(),
    /// #     item_keys: ItemKeys::default(),
    /// # };
    /// let budget = ContextBudget::new(10_000, 0.1);
    /// let messages = [Message::from_legacy(Role::System, "You are a helpful agent.")];
    ///
    /// let turn = ContextAssembler::allocation(
    ///     &budget,
    ///     &memory,
    ///     &messages,
    ///     "skills",
    ///     &Tc,
    ///     0,
    ///     AllocationMode::Append { turn_cap: 500 },
    /// );
    ///
    /// assert!(turn.allocation.recent_history > 0);
    /// assert!(!turn.memory_first);
    /// ```
    #[must_use]
    pub fn allocation(
        budget: &ContextBudget,
        memory: &crate::input::ContextMemoryView,
        messages: &[Message],
        skills_prompt: &str,
        tc: &dyn TokenCounting,
        sidequest_turn_counter: u64,
        mode: AllocationMode,
    ) -> TurnAllocation {
        let memory_first = resolve_effective_strategy(memory, sidequest_turn_counter)
            == zeph_config::ContextStrategy::MemoryFirst;
        let system_prompt = messages
            .first()
            .filter(|m| m.role == Role::System)
            .map_or("", |m| m.content.as_str());
        let digest_tokens = memory
            .cached_session_digest
            .as_ref()
            .map_or(0, |(_, tokens)| *tokens);
        let allocation = budget.allocate_with_mode(crate::budget::BudgetAllocationInput {
            system_prompt,
            skills_prompt,
            token_counter: tc,
            graph_enabled: memory.graph_config.enabled,
            digest_tokens,
            memory_first,
            mode,
        });
        TurnAllocation {
            allocation,
            memory_first,
        }
    }

    /// Gather all context sources concurrently and return a [`PreparedContext`].
    ///
    /// Returns an empty `PreparedContext` immediately when `context_manager.budget` is `None`.
    ///
    /// # Errors
    ///
    /// Propagates errors from any async fetch operation.
    #[tracing::instrument(
        name = "context.assembler.gather",
        skip_all,
        fields(active_types = ?input.active_types)
    )]
    pub async fn gather(
        input: &ContextAssemblyInput<'_>,
    ) -> Result<PreparedContext, AssemblerError> {
        let Some(ref budget) = input.context_manager.budget else {
            return Ok(empty_prepared_context());
        };

        let memory = input.memory;
        let tc = input.token_counter;

        let TurnAllocation {
            allocation: alloc,
            memory_first,
        } = Self::allocation(
            budget,
            memory,
            input.messages,
            input.skills_prompt,
            tc,
            input.sidequest_turn_counter,
            input.allocation_mode,
        );

        let (recall_limit, min_sim) = correction_params(input.correction_config.as_ref());

        let router_ref: &dyn AsyncMemoryRouter = input.router.as_ref();

        tracing::debug!(
            active_sources = alloc.active_sources(),
            active_levels = ?input.active_levels,
            "context budget allocated"
        );

        let fetchers = schedule_context_fetchers(FetchScheduleContext {
            memory,
            tc,
            query: input.query,
            scrub: input.scrub,
            index: input.index,
            router_ref,
            alloc: &alloc,
            recall_limit,
            min_sim,
            active_levels: input.active_levels,
            active_types: input.active_types,
        });

        let mut prepared = empty_prepared_context();
        prepared.memory_first = memory_first;
        prepared.recent_history_budget = alloc.recent_history;

        drive_fetchers(fetchers, &mut prepared).await?;
        Ok(prepared)
    }
}

/// Clamp recall timeout to a safe minimum.
///
/// A configured value of 0 would disable spreading activation recall entirely;
/// clamping to 100ms preserves the user's intent while preventing a silent no-op.
pub fn effective_recall_timeout_ms(configured: u64) -> u64 {
    if configured == 0 {
        tracing::warn!(
            "recall_timeout_ms is 0, which would disable spreading activation recall; \
             clamping to 100ms"
        );
        100
    } else {
        configured
    }
}

use crate::input::ContextMemoryView;

/// Per-line label for graph facts from an untrusted ingest source; empty for trusted ones.
fn untrusted_label(trust: zeph_common::trust_level::TurnContextTrust) -> String {
    match trust {
        zeph_common::trust_level::TurnContextTrust::Trusted => String::new(),
        other => format!(", trust: {}", other.as_str()),
    }
}

#[tracing::instrument(name = "context.graph_facts", skip_all)]
#[expect(
    clippy::too_many_lines,
    reason = "fetch_graph_facts keeps ordered steps together because they share state and control flow"
)] // single-pass view-aware enrichment pipeline
pub(crate) async fn fetch_graph_facts(
    memory: &ContextMemoryView,
    query: &str,
    budget_tokens: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    use zeph_common::memory::{RecallView, SpreadingActivationParams, classify_graph_subgraph};

    if budget_tokens == 0 || !memory.graph_config.enabled {
        return Ok(None);
    }
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };
    let recall_limit = memory.graph_config.recall_limit;
    let temporal_decay_rate = memory.graph_config.temporal_decay_rate.get();
    let sa_config = &memory.graph_config.spreading_activation;

    // Fuse MemCoT semantic state into the recall query (spec §A8: state ≤ 2 × query.len()).
    let fused_query;
    let effective_query = if let Some(ref state) = memory.memcot_state {
        let max_state_bytes = 2 * query.len();
        let state_slice = zeph_common::text::truncate_to_bytes_ref(
            state,
            zeph_common::text::ByteLimit::new(max_state_bytes),
        );
        fused_query = format!("[state] {state_slice}\n{query}");
        &fused_query as &str
    } else {
        query
    };

    let edge_types = classify_graph_subgraph(effective_query);

    let view = match memory.memcot_config.recall_view {
        zeph_config::RecallViewConfig::ZoomIn => RecallView::ZoomIn,
        zeph_config::RecallViewConfig::ZoomOut => RecallView::ZoomOut,
        _ => RecallView::Head,
    };

    // Built unconditionally (not gated on `sa_config.enabled`) so it is available both for
    // an explicit `Synapse` strategy selection and for `Hybrid`'s classifier-fallback arm.
    let sa_params = Some(SpreadingActivationParams {
        decay_lambda: sa_config.decay_lambda.get(),
        max_hops: sa_config.max_hops,
        activation_threshold: sa_config.activation_threshold.get(),
        inhibition_threshold: sa_config.inhibition_threshold.get(),
        max_activated_nodes: sa_config.max_activated_nodes,
        temporal_decay_rate,
        seed_structural_weight: sa_config.seed_structural_weight.get(),
        seed_community_cap: sa_config.seed_community_cap,
        alpha: sa_config.alpha.get(),
    });

    // `sa_config.enabled` overrides any configured strategy to `Synapse`; otherwise the
    // configured `retrieval_strategy` takes effect verbatim.
    let retrieval_strategy = if sa_config.enabled {
        zeph_common::memory::GraphRetrievalStrategy::Synapse
    } else {
        match memory.graph_config.retrieval_strategy {
            zeph_config::memory::GraphRetrievalStrategy::Synapse => {
                zeph_common::memory::GraphRetrievalStrategy::Synapse
            }
            zeph_config::memory::GraphRetrievalStrategy::Bfs => {
                zeph_common::memory::GraphRetrievalStrategy::Bfs
            }
            zeph_config::memory::GraphRetrievalStrategy::AStar => {
                zeph_common::memory::GraphRetrievalStrategy::AStar
            }
            zeph_config::memory::GraphRetrievalStrategy::WaterCircles => {
                zeph_common::memory::GraphRetrievalStrategy::WaterCircles
            }
            zeph_config::memory::GraphRetrievalStrategy::BeamSearch => {
                zeph_common::memory::GraphRetrievalStrategy::BeamSearch
            }
            zeph_config::memory::GraphRetrievalStrategy::Hybrid => {
                zeph_common::memory::GraphRetrievalStrategy::Hybrid
            }
            _ => zeph_common::memory::GraphRetrievalStrategy::Synapse,
        }
    };

    let timeout_ms = effective_recall_timeout_ms(sa_config.recall_timeout_ms);
    let recall_fut = mem.recall_graph_facts(
        effective_query,
        GraphRecallParams {
            limit: recall_limit,
            view,
            zoom_out_neighbor_cap: memory.memcot_config.zoom_out_neighbor_cap,
            max_hops: memory.graph_config.max_hops,
            temporal_decay_rate,
            edge_types: &edge_types,
            spreading_activation: sa_params,
            retrieval_strategy,
            beam_width: memory.graph_config.beam_search.beam_width,
            ring_limit: memory.graph_config.watercircles.ring_limit,
        },
    );
    let recalled = match tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        recall_fut,
    )
    .await
    {
        Ok(Ok(facts)) => facts,
        Ok(Err(e)) => {
            tracing::warn!("graph recall failed: {e:#}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("graph recall timed out ({timeout_ms}ms)");
            Vec::new()
        }
    };

    if recalled.is_empty() {
        return Ok(None);
    }

    let mut body = String::from(GRAPH_FACTS_PREFIX);
    let mut tokens_so_far = tc.count_tokens(&body);

    let mut emitted_any = false;
    for rf in &recalled {
        let fact_key = ItemKeys::key("graph", &rf.fact);
        if memory.item_keys.is_excluded(fact_key) {
            continue;
        }
        let fact_text = rf.fact.replace(['\n', '\r', '<', '>'], " ");
        let trust_label = untrusted_label(rf.trust);
        let line = if let Some(score) = rf.activation_score {
            format!(
                "- {} (confidence: {:.2}, activation: {:.2}{trust_label})\n",
                fact_text, rf.confidence, score
            )
        } else {
            format!(
                "- {} (confidence: {:.2}{trust_label})\n",
                fact_text, rf.confidence
            )
        };
        let line_tokens = tc.count_tokens(&line);
        if tokens_so_far + line_tokens > budget_tokens {
            break;
        }
        body.push_str(&line);
        tokens_so_far += line_tokens;
        memory.item_keys.record("graph", fact_key);
        emitted_any = true;

        // Append ZoomOut neighbors after the head fact.
        for nb in &rf.neighbors {
            let nb_text = nb.fact.replace(['\n', '\r', '<', '>'], " ");
            let nb_line = format!(
                "  ~ {} (confidence: {:.2}{})\n",
                nb_text,
                nb.confidence,
                untrusted_label(nb.trust)
            );
            let nb_tokens = tc.count_tokens(&nb_line);
            if tokens_so_far + nb_tokens > budget_tokens {
                break;
            }
            body.push_str(&nb_line);
            tokens_so_far += nb_tokens;
        }

        // Append ZoomIn provenance snippet if present.
        if let Some(ref snippet) = rf.provenance_snippet {
            let snip_line = format!(
                "  [source: {}]\n",
                snippet.replace(['\n', '\r', '<', '>'], " ")
            );
            let snip_tokens = tc.count_tokens(&snip_line);
            if tokens_so_far + snip_tokens <= budget_tokens {
                body.push_str(&snip_line);
                tokens_so_far += snip_tokens;
            }
        }
    }

    if !emitted_any {
        return Ok(None);
    }

    Ok(Some(Message::from_legacy(Role::System, body)))
}

/// Greedily append pre-formatted `lines` to a `prefix` while staying within `budget_tokens`.
///
/// Shared by fetchers whose body is "prefix + one line per recalled item, truncated at
/// budget" (persona facts, trajectory hints, tree memory, semantic recall, document RAG,
/// summaries, cross-session recall). Returns `None` when no line fit (i.e. the body is
/// still just `prefix`), signalling the caller to skip injection entirely.
///
/// Lines whose [`ItemKeys`] key (scoped by `source`) is already present in history are skipped
/// before the budget check, so a repeated item never consumes budget a new one could use.
/// Emitted lines are recorded in `keys`.
fn append_budgeted_lines(
    source: &'static str,
    prefix: &str,
    lines: impl Iterator<Item = String>,
    budget_tokens: usize,
    tc: &dyn TokenCounting,
    keys: &ItemKeys,
) -> Option<String> {
    let mut body = String::from(prefix);
    let mut tokens_so_far = tc.count_tokens(&body);

    for line in lines {
        let key = ItemKeys::key(source, &line);
        if keys.is_excluded(key) {
            continue;
        }
        let line_tokens = tc.count_tokens(&line);
        if tokens_so_far + line_tokens > budget_tokens {
            break;
        }
        body.push_str(&line);
        tokens_so_far += line_tokens;
        keys.record(source, key);
    }

    if body == prefix { None } else { Some(body) }
}

/// Runs `fut` under [`MEMORY_FETCH_TIMEOUT_MS`], degrading to an empty `Vec` and logging a
/// warning tagged with `label` on timeout, while still propagating a genuine backend error.
///
/// Shared by fetchers whose failure mode is "stalled backend degrades to no results" (persona
/// facts, trajectory hints, tree memory, reasoning strategies, corrections, semantic recall,
/// document RAG, summaries, cross-session recall). `fetch_graph_facts` needs a three-way
/// timeout/error/success split — it treats a backend error the same as a timeout — and is not
/// a fit for this helper.
async fn fetch_with_timeout<T>(
    label: &str,
    fut: impl Future<Output = Result<Vec<T>, Box<dyn std::error::Error + Send + Sync>>>,
) -> Result<Vec<T>, AssemblerError> {
    if let Ok(result) = tokio::time::timeout(
        std::time::Duration::from_millis(MEMORY_FETCH_TIMEOUT_MS),
        fut,
    )
    .await
    {
        result.map_err(AssemblerError::Memory)
    } else {
        tracing::warn!("{label} timed out ({MEMORY_FETCH_TIMEOUT_MS}ms)");
        Ok(Vec::new())
    }
}

#[tracing::instrument(name = "context.persona_facts", skip_all)]
pub(crate) async fn fetch_persona_facts(
    memory: &ContextMemoryView,
    budget_tokens: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    if budget_tokens == 0 || !memory.persona_config.enabled {
        return Ok(None);
    }
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };

    let min_confidence = memory.persona_config.min_confidence;
    let facts = fetch_with_timeout(
        "persona facts load",
        mem.load_persona_facts(min_confidence.get()),
    )
    .await?;

    if facts.is_empty() {
        return Ok(None);
    }

    let lines = facts
        .iter()
        .map(|fact| format!("[{}] {}\n", fact.category, fact.content));
    Ok(append_budgeted_lines(
        "persona",
        crate::slot::PERSONA_PREFIX,
        lines,
        budget_tokens,
        tc,
        &memory.item_keys,
    )
    .map(|body| Message::from_legacy(Role::System, body)))
}

#[tracing::instrument(name = "context.trajectory_hints", skip_all)]
pub(crate) async fn fetch_trajectory_hints(
    memory: &ContextMemoryView,
    budget_tokens: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    if budget_tokens == 0 || !memory.trajectory_config.enabled {
        return Ok(None);
    }
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };

    let top_k = memory.trajectory_config.recall_top_k;
    let min_conf = memory.trajectory_config.min_confidence;
    // Load procedural trajectory entries via the backend abstraction.
    // The "procedural" filter maps to the same tier used by the original
    // sqlite().load_trajectory_entries(Some("procedural"), top_k) call.
    let entries = fetch_with_timeout(
        "trajectory entries load",
        mem.load_trajectory_entries(Some("procedural"), top_k),
    )
    .await?;

    if entries.is_empty() {
        return Ok(None);
    }

    let lines = entries
        .iter()
        .filter(|e| e.confidence >= min_conf.get())
        .take(top_k)
        .map(|entry| format!("- {}: {}\n", entry.intent, entry.outcome));
    Ok(append_budgeted_lines(
        "trajectory",
        crate::slot::TRAJECTORY_PREFIX,
        lines,
        budget_tokens,
        tc,
        &memory.item_keys,
    )
    .map(|body| Message::from_legacy(Role::System, body)))
}

#[tracing::instrument(name = "context.tree_memory", skip_all)]
pub(crate) async fn fetch_tree_memory(
    memory: &ContextMemoryView,
    budget_tokens: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    if budget_tokens == 0 || !memory.tree_config.enabled {
        return Ok(None);
    }
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };

    let top_k = memory.tree_config.recall_top_k;
    let nodes = fetch_with_timeout("tree nodes load", mem.load_tree_nodes(1, top_k)).await?;

    if nodes.is_empty() {
        return Ok(None);
    }

    let lines = nodes
        .iter()
        .take(top_k)
        .map(|node| format!("- {}\n", node.content));
    Ok(append_budgeted_lines(
        "tree",
        crate::slot::TREE_MEMORY_PREFIX,
        lines,
        budget_tokens,
        tc,
        &memory.item_keys,
    )
    .map(|body| Message::from_legacy(Role::System, body)))
}

#[tracing::instrument(name = "context.reasoning_strategies", skip_all)]
pub(crate) async fn fetch_reasoning_strategies(
    memory: &ContextMemoryView,
    query: &str,
    budget_tokens: usize,
    top_k: usize,
    tc: &dyn TokenCounting,
) -> Result<(Option<Message>, Option<tokio::task::JoinHandle<()>>), AssemblerError> {
    // S1: enforce the ≤500-token spec cap documented in ReasoningConfig.
    let budget_tokens = budget_tokens.min(500);
    if budget_tokens == 0 {
        return Ok((None, None));
    }
    let Some(ref mem) = memory.memory else {
        return Ok((None, None));
    };

    let strategies = fetch_with_timeout(
        "reasoning strategies retrieval",
        mem.retrieve_reasoning_strategies(query, top_k),
    )
    .await?;

    if strategies.is_empty() {
        return Ok((None, None));
    }

    let mut body = String::from(crate::slot::REASONING_PREFIX);
    let mut tokens_so_far = tc.count_tokens(&body);
    let mut injected_ids: Vec<String> = Vec::new();

    for s in strategies.iter().take(top_k) {
        // S-Med1: sanitize distilled summaries to prevent stored injection payloads
        // from reaching the system prompt (mirrors fetch_graph_facts scrub pattern).
        let safe_summary = s.summary.replace(['\n', '\r', '<', '>'], " ");
        let line = format!("- [{}] {}\n", s.outcome, safe_summary);
        let key = ItemKeys::key("reasoning", &line);
        if memory.item_keys.is_excluded(key) {
            continue;
        }
        let line_tokens = tc.count_tokens(&line);
        if tokens_so_far + line_tokens > budget_tokens {
            break;
        }
        body.push_str(&line);
        tokens_so_far += line_tokens;
        memory.item_keys.record("reasoning", key);
        injected_ids.push(s.id.clone());
    }

    if body == crate::slot::REASONING_PREFIX {
        return Ok((None, None));
    }

    // C4 split: mark_used only for strategies that made it past budget truncation.
    // Spawn the task and return the handle so the caller can track it (async discipline rule:
    // fire-and-forget tasks MUST be tracked; handle stored in PreparedContext::background_tasks).
    let handle = if injected_ids.is_empty() {
        None
    } else {
        let mem_clone = mem.clone();
        let mark_used = async move {
            if let Err(e) = mem_clone.mark_reasoning_used(&injected_ids).await {
                tracing::warn!(error = %e, "reasoning: mark_used failed");
            }
        };
        Some(tokio::spawn(mark_used)) // EXEMPT: handle returned to caller via PreparedContext::background_tasks
    };

    Ok((Some(Message::from_legacy(Role::System, body)), handle))
}

#[tracing::instrument(name = "context.corrections", skip_all)]
pub(crate) async fn fetch_corrections(
    memory: &ContextMemoryView,
    query: &str,
    limit: usize,
    min_score: f32,
    scrub: fn(&str) -> std::borrow::Cow<'_, str>,
) -> Result<Option<Message>, AssemblerError> {
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };
    let corrections = fetch_with_timeout(
        "corrections retrieval",
        mem.retrieve_corrections(query, limit, min_score),
    )
    .await?;
    if corrections.is_empty() {
        return Ok(None);
    }
    let mut text = String::from(CORRECTIONS_PREFIX);
    for c in &corrections {
        let line = format!(
            "- Past user correction: \"{}\"\n",
            scrub(&c.correction_text)
        );
        if memory.item_keys.admit("correction", &line) {
            text.push_str(&line);
        }
    }
    if text == CORRECTIONS_PREFIX {
        return Ok(None);
    }
    Ok(Some(Message::from_legacy(Role::System, text)))
}

#[tracing::instrument(name = "context.semantic_recall", skip_all)]
pub(crate) async fn fetch_semantic_recall(
    memory: &ContextMemoryView,
    query: &str,
    token_budget: usize,
    tc: &dyn TokenCounting,
    router: Option<&dyn AsyncMemoryRouter>,
) -> Result<(Option<Message>, Option<f32>), AssemblerError> {
    let Some(ref mem) = memory.memory else {
        return Ok((None, None));
    };
    if memory.recall_limit == 0 || token_budget == 0 {
        return Ok((None, None));
    }

    let recalled = fetch_with_timeout(
        "semantic recall",
        mem.recall(query, memory.recall_limit, router),
    )
    .await?;
    if recalled.is_empty() {
        return Ok((None, None));
    }

    let top_score = recalled.first().map(|r| r.score);

    let lines = recalled
        .iter()
        .filter(|item| {
            !item.content.starts_with("[skipped]") && !item.content.starts_with("[stopped]")
        })
        .map(|item| format!("- [{}] {}\n", item.role, item.content));

    match append_budgeted_lines(
        "recall",
        RECALL_PREFIX,
        lines,
        token_budget,
        tc,
        &memory.item_keys,
    ) {
        Some(text) => Ok((
            Some(Message::from_parts(
                Role::System,
                vec![MessagePart::Recall { text }],
            )),
            top_score,
        )),
        None => Ok((None, None)),
    }
}

#[tracing::instrument(name = "context.document_rag", skip_all)]
pub(crate) async fn fetch_document_rag(
    memory: &ContextMemoryView,
    query: &str,
    token_budget: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    if !memory.document_config.rag_enabled || token_budget == 0 {
        return Ok(None);
    }
    let Some(ref mem) = memory.memory else {
        return Ok(None);
    };

    let collection = &memory.document_config.collection;
    let top_k = memory.document_config.top_k;
    let chunks = fetch_with_timeout(
        "document RAG search",
        mem.search_document_collection(collection, query, top_k),
    )
    .await?;
    if chunks.is_empty() {
        return Ok(None);
    }

    let lines = chunks
        .iter()
        .filter(|chunk| !chunk.text.is_empty())
        .map(|chunk| format!("{}\n", chunk.text));

    Ok(append_budgeted_lines(
        "doc_rag",
        DOCUMENT_RAG_PREFIX,
        lines,
        token_budget,
        tc,
        &memory.item_keys,
    )
    .map(|text| Message {
        role: Role::System,
        content: text,
        parts: vec![],
        metadata: MessageMetadata::default(),
    }))
}

#[tracing::instrument(name = "context.summaries", skip_all)]
pub(crate) async fn fetch_summaries(
    memory: &ContextMemoryView,
    token_budget: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    let (Some(mem), Some(cid)) = (&memory.memory, memory.conversation_id) else {
        return Ok(None);
    };
    if token_budget == 0 {
        return Ok(None);
    }

    let summaries = fetch_with_timeout("summaries load", mem.load_summaries(cid)).await?;
    if summaries.is_empty() {
        return Ok(None);
    }

    let lines = summaries.iter().rev().map(|summary| {
        let first = summary.first_message_id.unwrap_or(0);
        let last = summary.last_message_id.unwrap_or(0);
        format!("- Messages {first}-{last}: {}\n", summary.content)
    });

    Ok(append_budgeted_lines(
        "summary",
        SUMMARY_PREFIX,
        lines,
        token_budget,
        tc,
        &memory.item_keys,
    )
    .map(|text| Message::from_parts(Role::System, vec![MessagePart::Summary { text }])))
}

#[tracing::instrument(name = "context.cross_session", skip_all)]
pub(crate) async fn fetch_cross_session(
    memory: &ContextMemoryView,
    query: &str,
    token_budget: usize,
    tc: &dyn TokenCounting,
) -> Result<Option<Message>, AssemblerError> {
    let (Some(mem), Some(cid)) = (&memory.memory, memory.conversation_id) else {
        return Ok(None);
    };
    if token_budget == 0 {
        return Ok(None);
    }

    let threshold = memory.cross_session_score_threshold;
    let summaries = fetch_with_timeout(
        "cross-session search",
        mem.search_session_summaries(query, 5, Some(cid)),
    )
    .await?;
    let results: Vec<_> = summaries
        .into_iter()
        .filter(|r| r.score >= threshold)
        .collect();
    if results.is_empty() {
        return Ok(None);
    }

    let lines = results
        .iter()
        .map(|item| format!("- {}\n", item.summary_text));

    Ok(append_budgeted_lines(
        "cross_session",
        CROSS_SESSION_PREFIX,
        lines,
        token_budget,
        tc,
        &memory.item_keys,
    )
    .map(|text| Message::from_parts(Role::System, vec![MessagePart::CrossSession { text }])))
}

/// Compute how many tail messages to keep when the `MemoryFirst` strategy is active.
///
/// Always keeps at least 2 messages. The cut is placed by
/// [`zeph_llm::tool_pairing::pair_safe_cut`], so the kept tail never starts between a
/// `ToolUse` and its `ToolResult`.
///
/// `history_start` is the index of the first non-system message (typically 1).
#[must_use]
pub fn memory_first_keep_tail(messages: &[Message], history_start: usize) -> usize {
    let len = messages.len();
    let cut = len.saturating_sub(2).max(history_start);
    let cut = zeph_llm::tool_pairing::pair_safe_cut(messages, cut, history_start);
    (len - cut).max(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::ContextMemoryView;
    use zeph_common::memory::CompressionLevel;
    use zeph_config::{
        ContextStrategy, DocumentConfig, GraphConfig, PersonaConfig, ReasoningConfig,
        TrajectoryConfig, TreeConfig,
    };

    struct NaiveTokenCounter;
    impl zeph_common::memory::TokenCounting for NaiveTokenCounter {
        fn count_tokens(&self, text: &str) -> usize {
            text.split_whitespace().count()
        }
        fn count_tool_schema_tokens(&self, schema: &serde_json::Value) -> usize {
            schema.to_string().split_whitespace().count()
        }
    }

    fn empty_view() -> ContextMemoryView {
        ContextMemoryView {
            memory: None,
            conversation_id: None,
            recall_limit: 10,
            cross_session_score_threshold: 0.5,
            context_strategy: ContextStrategy::default(),
            crossover_turn_threshold: 5,
            cached_session_digest: None,
            graph_config: GraphConfig::default(),
            document_config: DocumentConfig::default(),
            persona_config: PersonaConfig::default(),
            trajectory_config: TrajectoryConfig::default(),
            reasoning_config: ReasoningConfig::default(),
            memcot_config: zeph_config::MemCotConfig::default(),
            memcot_state: None,
            tree_config: TreeConfig::default(),
            item_keys: ItemKeys::default(),
        }
    }

    // ── fetch_graph_facts ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_graph_facts_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_graph_facts_returns_none_when_budget_zero() {
        let mut view = empty_view();
        view.graph_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 0, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_graph_facts_returns_none_when_graph_disabled() {
        let mut view = empty_view();
        view.graph_config.enabled = false;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_persona_facts ───────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_persona_facts_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_persona_facts(&view, 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_persona_facts_returns_none_when_budget_zero() {
        let mut view = empty_view();
        view.persona_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_persona_facts(&view, 0, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_trajectory_hints ────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_trajectory_hints_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_trajectory_hints(&view, 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_trajectory_hints_returns_none_when_budget_zero() {
        let mut view = empty_view();
        view.trajectory_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_trajectory_hints(&view, 0, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_tree_memory ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_tree_memory_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_tree_memory(&view, 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_tree_memory_returns_none_when_budget_zero() {
        let mut view = empty_view();
        view.tree_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_tree_memory(&view, 0, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_corrections ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_corrections_returns_none_when_memory_is_none() {
        let view = empty_view();
        let result = fetch_corrections(&view, "test", 10, 0.5, |s| s.into())
            .await
            .unwrap();
        assert!(result.is_none());
    }

    // ── fetch_semantic_recall ─────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_semantic_recall_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_semantic_recall(&view, "test", 1000, &tc, None)
            .await
            .unwrap();
        assert!(result.0.is_none() && result.1.is_none());
    }

    #[tokio::test]
    async fn fetch_semantic_recall_returns_none_when_budget_zero() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_semantic_recall(&view, "test", 0, &tc, None)
            .await
            .unwrap();
        assert!(result.0.is_none() && result.1.is_none());
    }

    // ── fetch_document_rag ────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_document_rag_returns_none_when_memory_is_none() {
        let mut view = empty_view();
        view.document_config.rag_enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_document_rag(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_document_rag_returns_none_when_rag_disabled() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_document_rag(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_summaries ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_summaries_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_summaries(&view, 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_cross_session ───────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_cross_session_returns_none_when_memory_is_none() {
        let view = empty_view();
        let tc = NaiveTokenCounter;
        let result = fetch_cross_session(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── levels_to_flags ───────────────────────────────────────────────────────

    #[test]
    fn levels_to_flags_empty_slice_enables_all_tiers() {
        let (e, p, d) = levels_to_flags(&[]);
        assert!(e, "episodic should be active for empty slice");
        assert!(p, "procedural should be active for empty slice");
        assert!(d, "declarative should be active for empty slice");
    }

    #[test]
    fn levels_to_flags_full_set_enables_all_tiers() {
        let all = &[
            CompressionLevel::Episodic,
            CompressionLevel::Procedural,
            CompressionLevel::Declarative,
        ];
        let (e, p, d) = levels_to_flags(all);
        assert!(e);
        assert!(p);
        assert!(d);
    }

    #[test]
    fn levels_to_flags_episodic_only() {
        let (e, p, d) = levels_to_flags(&[CompressionLevel::Episodic]);
        assert!(e);
        assert!(!p, "procedural should be inactive");
        assert!(!d, "declarative should be inactive");
    }

    #[test]
    fn levels_to_flags_episodic_and_procedural() {
        let (e, p, d) =
            levels_to_flags(&[CompressionLevel::Episodic, CompressionLevel::Procedural]);
        assert!(e);
        assert!(p);
        assert!(!d, "declarative should be inactive");
    }

    #[test]
    fn levels_to_flags_declarative_only() {
        let (e, p, d) = levels_to_flags(&[CompressionLevel::Declarative]);
        assert!(!e, "episodic should be inactive");
        assert!(!p, "procedural should be inactive");
        assert!(d);
    }

    // ── type_active (spec 004-16, MemGuard type-aware retrieval, #6086) ───────────

    #[test]
    fn type_active_empty_active_set_means_all_types() {
        assert!(type_active(&[], FunctionalType::Episodic));
        assert!(type_active(&[], FunctionalType::GraphFact));
        assert!(type_active(&[], FunctionalType::BehavioralRule));
    }

    #[test]
    fn type_active_nonempty_set_gates_by_membership() {
        let active = [FunctionalType::UserFact];
        assert!(type_active(&active, FunctionalType::UserFact));
        assert!(!type_active(&active, FunctionalType::Episodic));
        assert!(!type_active(&active, FunctionalType::GraphFact));
    }

    // ── schedule_context_fetchers type gating (spec 004-16, #6086) ────────────────

    struct NoopRouter;
    impl zeph_common::memory::MemoryRouter for NoopRouter {
        fn route(&self, _query: &str) -> zeph_common::memory::MemoryRoute {
            zeph_common::memory::MemoryRoute::default()
        }
    }
    impl AsyncMemoryRouter for NoopRouter {
        fn route_async<'a>(
            &'a self,
            _query: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = zeph_common::memory::RoutingDecision> + Send + 'a>,
        > {
            Box::pin(async move {
                zeph_common::memory::RoutingDecision {
                    route: zeph_common::memory::MemoryRoute::default(),
                    confidence: 1.0,
                    reasoning: None,
                }
            })
        }
    }

    /// View with every budget-gated fetcher's own config enabled, so that whether a fetcher is
    /// *scheduled* depends only on the tier/type gate under test, not on the fetcher's own
    /// budget/enabled guard. Mirrors `empty_view` but flips every relevant flag on.
    fn full_active_view() -> ContextMemoryView {
        let mut view = empty_view();
        view.persona_config.context_budget_tokens = 100;
        view.trajectory_config.context_budget_tokens = 100;
        view.tree_config.context_budget_tokens = 100;
        view.reasoning_config.enabled = true;
        view.reasoning_config.context_budget_tokens = 100;
        view.document_config.rag_enabled = true;
        view
    }

    /// Budget allocation shared by [`schedule_all_budgeted`] callers: 100 tokens for every
    /// budget-gated slot, so scheduling depends only on the tier/type gate under test.
    fn test_budget_alloc() -> crate::budget::BudgetAllocation {
        crate::budget::BudgetAllocation {
            system_prompt: 0,
            skills: 0,
            summaries: 100,
            semantic_recall: 100,
            cross_session: 100,
            code_context: 100,
            graph_facts: 100,
            recent_history: 0,
            response_reserve: 0,
            session_digest: 0,
        }
    }

    fn schedule_all_budgeted<'r>(
        view: &'r ContextMemoryView,
        tc: &'r NaiveTokenCounter,
        router: &'r NoopRouter,
        alloc: &'r crate::budget::BudgetAllocation,
        active_types: &'r [FunctionalType],
    ) -> FuturesUnordered<CtxFuture<'r>> {
        schedule_context_fetchers(FetchScheduleContext {
            memory: view,
            tc,
            query: "query",
            scrub: |s| s.into(),
            index: None,
            router_ref: router,
            alloc,
            recall_limit: 10,
            min_sim: 0.5,
            active_levels: &[],
            active_types,
        })
    }

    #[test]
    fn schedule_context_fetchers_schedules_everything_when_active_types_empty() {
        let view = full_active_view();
        let tc = NaiveTokenCounter;
        let router = NoopRouter;
        let alloc = test_budget_alloc();
        let fetchers = schedule_all_budgeted(&view, &tc, &router, &alloc, &[]);
        // summaries, cross_session, semantic_recall, document_rag, corrections, graph_facts,
        // persona_facts, trajectory_hints, tree_memory, reasoning_strategies (code RAG excluded:
        // no IndexAccess passed).
        assert_eq!(fetchers.len(), 10);
    }

    #[test]
    fn schedule_context_fetchers_gates_to_user_fact_only_sc1() {
        // SC#1: with an active set of [UserFact], only fetch_persona_facts (plus the always-on
        // fetch_corrections) should be scheduled among the type-gated sources. Un-type-gated v2
        // slots (trajectory_hints, tree_memory, document_rag) still schedule under their own
        // existing activity/budget gate — they are not yet a FunctionalType axis (spec 004-16 §4).
        let view = full_active_view();
        let tc = NaiveTokenCounter;
        let router = NoopRouter;
        let active = [FunctionalType::UserFact];
        let alloc = test_budget_alloc();
        let fetchers = schedule_all_budgeted(&view, &tc, &router, &alloc, &active);
        // persona_facts + corrections + trajectory_hints + tree_memory + document_rag.
        assert_eq!(fetchers.len(), 5);
    }

    #[test]
    fn schedule_context_fetchers_document_rag_survives_episodic_exclusion_n2() {
        // N2 regression: excluding Episodic from the active set must not silently disable
        // document_rag — it shares a budget gate with semantic_recall but is not yet a gated
        // FunctionalType. Use GraphFact as the sole active type so Episodic is excluded.
        let view = full_active_view();
        let tc = NaiveTokenCounter;
        let router = NoopRouter;
        let active = [FunctionalType::GraphFact];
        let alloc = test_budget_alloc();
        let fetchers = schedule_all_budgeted(&view, &tc, &router, &alloc, &active);
        // graph_facts + corrections + trajectory_hints + tree_memory + document_rag.
        // Crucially: semantic_recall is absent (Episodic excluded) while document_rag is present.
        assert_eq!(fetchers.len(), 5);
    }

    #[test]
    fn schedule_context_fetchers_gates_cross_session_summary_both_slots() {
        // CrossSessionSummary gates both fetch_summaries and fetch_cross_session (spec 004-16 §4).
        let view = full_active_view();
        let tc = NaiveTokenCounter;
        let router = NoopRouter;
        let active = [FunctionalType::CrossSessionSummary];
        let alloc = test_budget_alloc();
        let fetchers = schedule_all_budgeted(&view, &tc, &router, &alloc, &active);
        // summaries + cross_session + corrections + trajectory_hints + tree_memory + document_rag.
        assert_eq!(fetchers.len(), 6);
    }

    // ── ContextAssembler::gather (SC#4, spec 004-16 §12.4) ─────────────────────────
    //
    // SC#4 requires the type-exclusion half to be measured at the PreparedContext/token layer,
    // not re-derived from `schedule_context_fetchers`'s scheduling counts alone (round-1 critic
    // finding S3: a count-proxy would stay green even if the gate scheduled the wrong fetcher).
    // This test drives the real `gather()` entry point end-to-end and asserts on the resulting
    // `PreparedContext` slots directly.

    #[tokio::test]
    async fn allocation_matches_the_history_budget_gather_reports() {
        let memory = empty_view();
        let mut context_manager = crate::manager::ContextManager::new();
        context_manager.budget = Some(crate::budget::ContextBudget::new(10_000, 0.1));
        let tc = NaiveTokenCounter;
        let messages = [Message::from_legacy(
            Role::System,
            "You are a helpful agent.",
        )];
        let mode = crate::budget::AllocationMode::Append { turn_cap: 500 };

        let turn = ContextAssembler::allocation(
            context_manager.budget.as_ref().unwrap(),
            &memory,
            &messages,
            "skills",
            &tc,
            0,
            mode,
        );
        let input = crate::input::ContextAssemblyInput {
            memory: &memory,
            context_manager: &context_manager,
            token_counter: &tc,
            skills_prompt: "skills",
            index: None,
            correction_config: None,
            sidequest_turn_counter: 0,
            messages: &messages,
            query: "q",
            scrub: |s| s.into(),
            active_levels: &[],
            active_types: &[],
            router: Box::new(NoopRouter),
            planned_next_tools: &[],
            allocation_mode: mode,
        };
        let prepared = ContextAssembler::gather(&input).await.unwrap();

        assert!(turn.allocation.recent_history > 0);
        assert_eq!(
            prepared.recent_history_budget,
            turn.allocation.recent_history
        );
        assert_eq!(prepared.memory_first, turn.memory_first);
    }

    #[tokio::test]
    async fn gather_with_user_fact_active_type_excludes_other_slots_sc4() {
        let mock = MockMemoryBackend {
            persona_facts: vec![MemPersonaFact {
                category: "preference".to_string(),
                content: "prefers concise answers".to_string(),
            }],
            ..Default::default()
        };
        let mut memory = mock_view(mock);
        memory.persona_config.enabled = true;
        memory.persona_config.context_budget_tokens = 1000;
        memory.graph_config.enabled = true;
        memory.reasoning_config.enabled = true;
        memory.reasoning_config.context_budget_tokens = 500;
        memory.document_config.rag_enabled = false;

        let mut context_manager = crate::manager::ContextManager::new();
        context_manager.budget = Some(crate::budget::ContextBudget::new(128_000, 0.1));

        let tc = NaiveTokenCounter;
        let active_types = [FunctionalType::UserFact];

        let input = crate::input::ContextAssemblyInput {
            memory: &memory,
            context_manager: &context_manager,
            token_counter: &tc,
            skills_prompt: "",
            index: None,
            correction_config: None,
            sidequest_turn_counter: 0,
            messages: &[],
            query: "what do you know about me?",
            scrub: |s| s.into(),
            active_levels: &[],
            active_types: &active_types,
            router: Box::new(NoopRouter),
            planned_next_tools: &[],
            allocation_mode: crate::budget::AllocationMode::Replace,
        };

        let prepared = ContextAssembler::gather(&input).await.unwrap();

        assert!(
            prepared.recall.is_none(),
            "Episodic excluded from active set: recall must be None"
        );
        assert!(
            prepared.reasoning_hints.is_none(),
            "ReasoningStrategy excluded from active set: reasoning_hints must be None"
        );
        assert!(
            prepared.graph_facts.is_none(),
            "GraphFact excluded from active set: graph_facts must be None"
        );
        assert!(
            prepared.summaries.is_none(),
            "CrossSessionSummary excluded from active set: summaries must be None"
        );
        assert!(
            prepared.persona_facts.is_some(),
            "UserFact is in the active set: persona_facts must be Some"
        );
    }

    // ── fetch_reasoning_strategies ────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_reasoning_strategies_returns_none_when_memory_is_none() {
        let mut view = empty_view();
        view.reasoning_config.enabled = true;
        let tc = NaiveTokenCounter;
        let (result, handle) = fetch_reasoning_strategies(&view, "query", 1000, 3, &tc)
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(handle.is_none());
    }

    #[tokio::test]
    async fn fetch_reasoning_strategies_returns_none_when_budget_zero() {
        let mut view = empty_view();
        view.reasoning_config.enabled = true;
        let tc = NaiveTokenCounter;
        let (result, handle) = fetch_reasoning_strategies(&view, "query", 0, 3, &tc)
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(handle.is_none());
    }

    // ── MockMemoryBackend ─────────────────────────────────────────────────────

    use std::sync::{Arc, Mutex};
    use zeph_common::memory::{
        ContextMemoryBackend, GraphRecallParams, GraphRetrievalStrategy, MemCorrection,
        MemDocumentChunk, MemGraphFact, MemPersonaFact, MemReasoningStrategy, MemRecalledMessage,
        MemSessionSummary, MemSummary, MemTrajectoryEntry, MemTreeNode,
    };

    /// Known method names accepted by [`MockMemoryBackend::fail_on`].
    const KNOWN_FAIL_ON: &[&str] = &[
        "load_persona_facts",
        "load_trajectory_entries",
        "load_tree_nodes",
        "load_summaries",
        "retrieve_reasoning_strategies",
        "mark_reasoning_used",
        "retrieve_corrections",
        "recall",
        "recall_graph_facts",
        "search_session_summaries",
        "search_document_collection",
    ];

    #[derive(Default)]
    struct MockMemoryBackend {
        persona_facts: Vec<MemPersonaFact>,
        trajectory_entries: Vec<MemTrajectoryEntry>,
        tree_nodes: Vec<MemTreeNode>,
        summaries: Vec<MemSummary>,
        reasoning_strategies: Vec<MemReasoningStrategy>,
        corrections: Vec<MemCorrection>,
        recalled: Vec<MemRecalledMessage>,
        graph_facts: Vec<MemGraphFact>,
        session_summaries: Vec<MemSessionSummary>,
        document_chunks: Vec<MemDocumentChunk>,
        /// When `Some("method_name")`, that method returns `Err(...)`.
        fail_on: Option<&'static str>,
        /// When `Some(duration)`, `load_persona_facts` and `recall` sleep for `duration`
        /// before resolving — used to simulate a stalled backend for timeout-path tests.
        delay: Option<std::time::Duration>,
        /// Tracks IDs passed to `mark_reasoning_used`.
        marked_ids: Mutex<Vec<String>>,
        /// Records the `retrieval_strategy` passed to the most recent `recall_graph_facts`
        /// call — lets tests assert on the *effective* strategy resolved by `fetch_graph_facts`
        /// (e.g. the `sa_config.enabled` override rule, issue #6566) without needing a real
        /// `SemanticMemory` graph store.
        captured_retrieval_strategy: Mutex<Option<GraphRetrievalStrategy>>,
    }

    impl MockMemoryBackend {
        fn with_fail_on(method: &'static str) -> Self {
            debug_assert!(
                KNOWN_FAIL_ON.contains(&method),
                "unknown fail_on method name: {method}"
            );
            Self {
                fail_on: Some(method),
                ..Default::default()
            }
        }

        fn fail_err(method: &str) -> Box<dyn std::error::Error + Send + Sync> {
            format!("mock error in {method}").into()
        }
    }

    impl ContextMemoryBackend for MockMemoryBackend {
        fn load_persona_facts<'a>(
            &'a self,
            _min_confidence: f64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemPersonaFact>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("load_persona_facts") {
                Err(Self::fail_err("load_persona_facts"))
            } else {
                Ok(self.persona_facts.clone())
            };
            let delay = self.delay;
            Box::pin(async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                result
            })
        }

        fn load_trajectory_entries<'a>(
            &'a self,
            _tier: Option<&'a str>,
            _top_k: usize,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemTrajectoryEntry>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("load_trajectory_entries") {
                Err(Self::fail_err("load_trajectory_entries"))
            } else {
                Ok(self.trajectory_entries.clone())
            };
            Box::pin(async move { result })
        }

        fn load_tree_nodes<'a>(
            &'a self,
            _level: u32,
            _top_k: usize,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<MemTreeNode>, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("load_tree_nodes") {
                Err(Self::fail_err("load_tree_nodes"))
            } else {
                Ok(self.tree_nodes.clone())
            };
            Box::pin(async move { result })
        }

        fn load_summaries<'a>(
            &'a self,
            _conversation_id: i64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<MemSummary>, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("load_summaries") {
                Err(Self::fail_err("load_summaries"))
            } else {
                Ok(self.summaries.clone())
            };
            Box::pin(async move { result })
        }

        fn retrieve_reasoning_strategies<'a>(
            &'a self,
            _query: &'a str,
            _top_k: usize,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemReasoningStrategy>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("retrieve_reasoning_strategies") {
                Err(Self::fail_err("retrieve_reasoning_strategies"))
            } else {
                Ok(self.reasoning_strategies.clone())
            };
            Box::pin(async move { result })
        }

        fn mark_reasoning_used<'a>(
            &'a self,
            ids: &'a [String],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<(), Box<dyn std::error::Error + Send + Sync>>,
                    > + Send
                    + 'a,
            >,
        > {
            if self.fail_on == Some("mark_reasoning_used") {
                return Box::pin(async move { Err(Self::fail_err("mark_reasoning_used")) });
            }
            let mut guard = self.marked_ids.lock().expect("marked_ids poisoned");
            guard.extend_from_slice(ids);
            Box::pin(async move { Ok(()) })
        }

        fn retrieve_corrections<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
            _min_score: f32,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemCorrection>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("retrieve_corrections") {
                Err(Self::fail_err("retrieve_corrections"))
            } else {
                Ok(self.corrections.clone())
            };
            Box::pin(async move { result })
        }

        fn recall<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
            _router: Option<&'a dyn zeph_common::memory::AsyncMemoryRouter>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemRecalledMessage>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("recall") {
                Err(Self::fail_err("recall"))
            } else {
                Ok(self.recalled.clone())
            };
            let delay = self.delay;
            Box::pin(async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                result
            })
        }

        fn recall_graph_facts<'a>(
            &'a self,
            _query: &'a str,
            params: GraphRecallParams<'a>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemGraphFact>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            *self.captured_retrieval_strategy.lock().unwrap() = Some(params.retrieval_strategy);
            let result = if self.fail_on == Some("recall_graph_facts") {
                Err(Self::fail_err("recall_graph_facts"))
            } else {
                Ok(self.graph_facts.clone())
            };
            Box::pin(async move { result })
        }

        fn search_session_summaries<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
            _current_conversation_id: Option<i64>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemSessionSummary>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("search_session_summaries") {
                Err(Self::fail_err("search_session_summaries"))
            } else {
                Ok(self.session_summaries.clone())
            };
            Box::pin(async move { result })
        }

        fn search_document_collection<'a>(
            &'a self,
            _collection: &'a str,
            _query: &'a str,
            _top_k: usize,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<MemDocumentChunk>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let result = if self.fail_on == Some("search_document_collection") {
                Err(Self::fail_err("search_document_collection"))
            } else {
                Ok(self.document_chunks.clone())
            };
            Box::pin(async move { result })
        }
    }

    fn mock_view(mock: MockMemoryBackend) -> ContextMemoryView {
        let mut v = empty_view();
        v.memory = Some(Arc::new(mock));
        v
    }

    // ── fetch_graph_facts (happy path) ────────────────────────────────────────

    #[tokio::test]
    async fn fetch_graph_facts_returns_message_when_memory_present() {
        let mock = MockMemoryBackend {
            graph_facts: vec![zeph_common::memory::MemGraphFact {
                fact: "Rust is fast".to_string(),
                confidence: 0.9,
                activation_score: None,
                neighbors: vec![],
                provenance_snippet: None,
                trust: zeph_common::trust_level::TurnContextTrust::Trusted,
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        // recall_timeout_ms must be non-zero or it gets clamped to 100ms
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_some(), "expected Some message");
        let msg = result.unwrap();
        assert!(
            msg.content.contains("Rust is fast"),
            "expected fact text in output, got: {}",
            msg.content
        );
        assert!(
            msg.content.starts_with(GRAPH_FACTS_PREFIX),
            "expected GRAPH_FACTS_PREFIX"
        );
    }

    #[tokio::test]
    async fn fetch_graph_facts_swallows_error_and_returns_none() {
        let mock = MockMemoryBackend::with_fail_on("recall_graph_facts");
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        // B1: fetch_graph_facts swallows errors via tracing::warn! and returns Ok(None)
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(
            result.is_none(),
            "expected None when recall_graph_facts errors"
        );
    }

    #[tokio::test]
    async fn fetch_graph_facts_returns_none_when_facts_empty() {
        let mock = MockMemoryBackend::default(); // empty graph_facts
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    // ── fetch_graph_facts retrieval_strategy resolution (issue #6566) ─────────

    /// `sa_config.enabled = true` must force the effective strategy to `Synapse`
    /// regardless of the configured `retrieval_strategy` — the override rule ported
    /// verbatim from the pre-existing (previously dead) dispatch code.
    #[tokio::test]
    async fn fetch_graph_facts_forces_synapse_when_spreading_activation_enabled_regardless_of_configured_strategy()
     {
        let mock = Arc::new(MockMemoryBackend::default());
        let mut view = empty_view();
        view.memory = Some(mock.clone());
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        view.graph_config.spreading_activation.enabled = true;
        // Configured strategy is deliberately non-default/non-Synapse to prove the override
        // rule wins regardless of what `retrieval_strategy` is set to.
        view.graph_config.retrieval_strategy =
            zeph_config::memory::GraphRetrievalStrategy::BeamSearch;
        let tc = NaiveTokenCounter;

        fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();

        assert_eq!(
            *mock.captured_retrieval_strategy.lock().unwrap(),
            Some(GraphRetrievalStrategy::Synapse),
            "sa_config.enabled=true must override retrieval_strategy=BeamSearch to Synapse"
        );
    }

    /// Documents a real behavior change introduced by the #6566 fix: with a fully-default
    /// `GraphConfig` (`spreading_activation.enabled = false`, `retrieval_strategy` at its own
    /// default), the live path now resolves to `Synapse` (`recall_graph_activated`) — not the
    /// pre-fix live behavior of plain BFS (`recall_graph`), since `sa_params` was previously
    /// only built when `enabled = true`. `GraphRetrievalStrategy::default()` is `Synapse`, and
    /// the override rule only forces `Synapse` when SA is *on*; when SA is off it now trusts
    /// `retrieval_strategy` verbatim, which itself defaults to `Synapse`. This test exists so
    /// the change is impossible to miss in review — it is not something to "fix" here; see
    /// the developer's handoff (`.local/handoff/2026-07-20T18-05-09-developer.md`) for the
    /// full trade-off discussion.
    #[tokio::test]
    async fn fetch_graph_facts_default_config_resolves_to_synapse_not_bfs() {
        let mock = Arc::new(MockMemoryBackend::default());
        let mut view = empty_view();
        view.memory = Some(mock.clone());
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        // Everything else left at `GraphConfig::default()`: spreading_activation.enabled =
        // false, retrieval_strategy = GraphRetrievalStrategy::default() = Synapse.
        let tc = NaiveTokenCounter;

        fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();

        assert_eq!(
            *mock.captured_retrieval_strategy.lock().unwrap(),
            Some(GraphRetrievalStrategy::Synapse),
            "fully-default GraphConfig must resolve to Synapse, not Bfs — a real behavior \
             change versus the pre-#6566 live path, flagged for reviewer sign-off"
        );
    }

    // ── fetch_persona_facts ───────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_persona_facts_returns_message_when_persona_enabled() {
        let mock = MockMemoryBackend {
            persona_facts: vec![MemPersonaFact {
                category: "preference".to_string(),
                content: "prefers concise answers".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.persona_config.enabled = true;
        view.persona_config.context_budget_tokens = 1000;
        let tc = NaiveTokenCounter;
        let result = fetch_persona_facts(&view, 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("preference"));
        assert!(msg.content.contains("prefers concise answers"));
        assert!(msg.content.starts_with(crate::slot::PERSONA_PREFIX));
    }

    #[tokio::test]
    async fn fetch_persona_facts_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("load_persona_facts");
        let mut view = mock_view(mock);
        view.persona_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_persona_facts(&view, 1000, &tc).await;
        assert!(
            result.is_err(),
            "expected Err from load_persona_facts failure"
        );
    }

    // ── fetch_trajectory_hints ────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_trajectory_hints_returns_message_when_trajectory_enabled() {
        let mock = MockMemoryBackend {
            trajectory_entries: vec![MemTrajectoryEntry {
                intent: "summarize code".to_string(),
                outcome: "produced concise summary".to_string(),
                confidence: 0.9,
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.trajectory_config.enabled = true;
        view.trajectory_config.context_budget_tokens = 1000;
        view.trajectory_config.min_confidence = const { zeph_config::UnitClosed64::literal(0.5) };
        let tc = NaiveTokenCounter;
        let result = fetch_trajectory_hints(&view, 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("summarize code"));
        assert!(msg.content.starts_with(crate::slot::TRAJECTORY_PREFIX));
    }

    #[tokio::test]
    async fn fetch_trajectory_hints_passes_tier_filter() {
        // I1: confidence filtering — entry below min_confidence must be excluded,
        // entry above must be present. Verifies the .filter(|e| e.confidence >= min_conf) branch.
        let mock = MockMemoryBackend {
            trajectory_entries: vec![
                MemTrajectoryEntry {
                    intent: "debug async code".to_string(),
                    outcome: "fixed deadlock".to_string(),
                    confidence: 0.85,
                },
                MemTrajectoryEntry {
                    intent: "low confidence task".to_string(),
                    outcome: "irrelevant".to_string(),
                    confidence: 0.3,
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.trajectory_config.enabled = true;
        view.trajectory_config.context_budget_tokens = 1000;
        view.trajectory_config.min_confidence = const { zeph_config::UnitClosed64::literal(0.5) };
        let tc = NaiveTokenCounter;
        let result = fetch_trajectory_hints(&view, 1000, &tc).await.unwrap();
        assert!(result.is_some(), "expected Some message");
        let msg = result.unwrap();
        assert!(
            msg.content.contains("debug async code"),
            "high-confidence entry must be included"
        );
        assert!(
            !msg.content.contains("low confidence task"),
            "entry below min_confidence must be filtered out"
        );
    }

    #[tokio::test]
    async fn fetch_trajectory_hints_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("load_trajectory_entries");
        let mut view = mock_view(mock);
        view.trajectory_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_trajectory_hints(&view, 1000, &tc).await;
        assert!(result.is_err());
    }

    // ── fetch_tree_memory ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_tree_memory_returns_message_when_tree_enabled() {
        let mock = MockMemoryBackend {
            tree_nodes: vec![MemTreeNode {
                content: "Topic: async Rust patterns".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.tree_config.enabled = true;
        view.tree_config.context_budget_tokens = 1000;
        let tc = NaiveTokenCounter;
        let result = fetch_tree_memory(&view, 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("async Rust patterns"));
        assert!(msg.content.starts_with(crate::slot::TREE_MEMORY_PREFIX));
    }

    #[tokio::test]
    async fn fetch_tree_memory_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("load_tree_nodes");
        let mut view = mock_view(mock);
        view.tree_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_tree_memory(&view, 1000, &tc).await;
        assert!(result.is_err());
    }

    // ── fetch_corrections ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_corrections_returns_message_when_corrections_present() {
        let mock = MockMemoryBackend {
            corrections: vec![MemCorrection {
                correction_text: "use snake_case not camelCase".to_string(),
            }],
            ..Default::default()
        };
        let view = mock_view(mock);
        let result = fetch_corrections(&view, "query", 10, 0.5, |s| s.into())
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("snake_case"));
        assert!(msg.content.starts_with(CORRECTIONS_PREFIX));
    }

    #[tokio::test]
    async fn fetch_corrections_propagates_error() {
        // fetch_corrections uses map_err(AssemblerError::Memory)? so retrieve_corrections
        // errors are propagated instead of silently discarded.
        let mock = MockMemoryBackend::with_fail_on("retrieve_corrections");
        let view = mock_view(mock);
        let result = fetch_corrections(&view, "query", 10, 0.5, |s| s.into()).await;
        assert!(result.is_err(), "expected Err, got {result:?}");
    }

    // ── fetch_semantic_recall ─────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_semantic_recall_returns_message_with_content() {
        let mock = MockMemoryBackend {
            recalled: vec![
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "how does tokio work".to_string(),
                    score: 0.95,
                },
                MemRecalledMessage {
                    role: "assistant".to_string(),
                    content: "tokio is an async runtime".to_string(),
                    score: 0.88,
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let tc = NaiveTokenCounter;
        let (msg, score) = fetch_semantic_recall(&view, "tokio", 1000, &tc, None)
            .await
            .unwrap();
        assert!(msg.is_some(), "expected Some message");
        // I4: verify score equals first message's score
        assert!(score.is_some_and(|s| (s - 0.95_f32).abs() < f32::EPSILON));
        let msg = msg.unwrap();
        // content is in parts.Recall so check parts
        let has_recall_part = msg.parts.iter().any(|p| {
            if let zeph_llm::provider::MessagePart::Recall { text } = p {
                text.contains("how does tokio work")
            } else {
                false
            }
        });
        assert!(has_recall_part, "expected recalled content in Recall part");
    }

    #[tokio::test]
    async fn fetch_semantic_recall_returns_none_when_recalled_empty() {
        let mock = MockMemoryBackend::default();
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let tc = NaiveTokenCounter;
        let (msg, score) = fetch_semantic_recall(&view, "query", 1000, &tc, None)
            .await
            .unwrap();
        assert!(msg.is_none());
        assert!(score.is_none());
    }

    #[tokio::test]
    async fn fetch_semantic_recall_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("recall");
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let tc = NaiveTokenCounter;
        let result = fetch_semantic_recall(&view, "query", 1000, &tc, None).await;
        assert!(result.is_err());
    }

    // ── fetch_document_rag ────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_document_rag_returns_message_when_rag_enabled() {
        let mock = MockMemoryBackend {
            document_chunks: vec![MemDocumentChunk {
                text: "Rust ownership rules prevent data races".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.document_config.rag_enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_document_rag(&view, "ownership", 1000, &tc)
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("ownership rules"));
        assert!(msg.content.starts_with(DOCUMENT_RAG_PREFIX));
    }

    #[tokio::test]
    async fn fetch_document_rag_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("search_document_collection");
        let mut view = mock_view(mock);
        view.document_config.rag_enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_document_rag(&view, "query", 1000, &tc).await;
        assert!(result.is_err());
    }

    // ── fetch_summaries ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_summaries_returns_message_when_summaries_present() {
        let mock = MockMemoryBackend {
            summaries: vec![MemSummary {
                first_message_id: Some(1),
                last_message_id: Some(5),
                content: "User asked about async Rust".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.conversation_id = Some(42);
        let tc = NaiveTokenCounter;
        let result = fetch_summaries(&view, 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        let has_summary_part = msg.parts.iter().any(|p| {
            if let zeph_llm::provider::MessagePart::Summary { text } = p {
                text.contains("Messages 1-5") && text.contains("async Rust")
            } else {
                false
            }
        });
        assert!(
            has_summary_part,
            "expected Summary part with messages range"
        );
    }

    #[tokio::test]
    async fn fetch_summaries_returns_none_without_conversation_id() {
        let mock = MockMemoryBackend {
            summaries: vec![MemSummary {
                first_message_id: Some(1),
                last_message_id: Some(5),
                content: "some content".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.conversation_id = None; // no conversation_id → must return None
        let tc = NaiveTokenCounter;
        let result = fetch_summaries(&view, 1000, &tc).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn fetch_summaries_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("load_summaries");
        let mut view = mock_view(mock);
        view.conversation_id = Some(42);
        let tc = NaiveTokenCounter;
        let result = fetch_summaries(&view, 1000, &tc).await;
        assert!(result.is_err());
    }

    // ── fetch_cross_session ───────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_cross_session_returns_message_when_results_present() {
        let mock = MockMemoryBackend {
            session_summaries: vec![MemSessionSummary {
                summary_text: "Previous session: debugging tokio deadlock".to_string(),
                score: 0.9,
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.conversation_id = Some(1);
        view.cross_session_score_threshold = 0.5;
        let tc = NaiveTokenCounter;
        let result = fetch_cross_session(&view, "async", 1000, &tc)
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        let has_cross_session_part = msg.parts.iter().any(|p| {
            if let zeph_llm::provider::MessagePart::CrossSession { text } = p {
                text.contains("tokio deadlock")
            } else {
                false
            }
        });
        assert!(has_cross_session_part);
    }

    #[tokio::test]
    async fn fetch_cross_session_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("search_session_summaries");
        let mut view = mock_view(mock);
        view.conversation_id = Some(1);
        let tc = NaiveTokenCounter;
        let result = fetch_cross_session(&view, "query", 1000, &tc).await;
        assert!(result.is_err());
    }

    // ── fetch_reasoning_strategies (happy path + mark_used) ──────────────────

    #[tokio::test]
    async fn fetch_reasoning_strategies_returns_message_and_marks_used() {
        let mock = Arc::new(MockMemoryBackend {
            reasoning_strategies: vec![
                MemReasoningStrategy {
                    id: "strat-1".to_string(),
                    outcome: "success".to_string(),
                    summary: "break the problem into small steps".to_string(),
                },
                MemReasoningStrategy {
                    id: "strat-2".to_string(),
                    outcome: "success".to_string(),
                    summary: "use tracing spans for debugging".to_string(),
                },
            ],
            ..Default::default()
        });
        let marked_ids = Arc::clone(&mock);
        let mut view = empty_view();
        view.memory = Some(mock);
        view.reasoning_config.enabled = true;
        view.reasoning_config.context_budget_tokens = 1000;
        let tc = NaiveTokenCounter;
        let (result, handle) = fetch_reasoning_strategies(&view, "debug", 1000, 5, &tc)
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.starts_with(crate::slot::REASONING_PREFIX));
        assert!(msg.content.contains("break the problem"));

        // Await the returned JoinHandle to ensure mark_reasoning_used completes before assertion.
        if let Some(h) = handle {
            h.await.expect("mark_reasoning_used task panicked");
        }

        let ids = marked_ids.marked_ids.lock().expect("marked_ids poisoned");
        assert!(
            ids.contains(&"strat-1".to_string()),
            "expected strat-1 marked"
        );
        assert!(
            ids.contains(&"strat-2".to_string()),
            "expected strat-2 marked"
        );
    }

    #[tokio::test]
    async fn fetch_reasoning_strategies_propagates_error() {
        let mock = MockMemoryBackend::with_fail_on("retrieve_reasoning_strategies");
        let mut view = mock_view(mock);
        view.reasoning_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_reasoning_strategies(&view, "query", 1000, 3, &tc).await;
        assert!(result.is_err());
    }

    // ── edge cases ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_semantic_recall_skips_skipped_and_stopped_messages() {
        let mock = MockMemoryBackend {
            recalled: vec![
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "[skipped] some content".to_string(),
                    score: 0.95,
                },
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "[stopped] other content".to_string(),
                    score: 0.90,
                },
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "valid content to recall".to_string(),
                    score: 0.85,
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let tc = NaiveTokenCounter;
        let (msg, _) = fetch_semantic_recall(&view, "query", 1000, &tc, None)
            .await
            .unwrap();
        assert!(msg.is_some());
        let msg = msg.unwrap();
        let full_text = msg.parts.iter().find_map(|p| {
            if let zeph_llm::provider::MessagePart::Recall { text } = p {
                Some(text.clone())
            } else {
                None
            }
        });
        let text = full_text.unwrap_or_default();
        assert!(
            !text.contains("[skipped]"),
            "skipped messages must be excluded"
        );
        assert!(
            !text.contains("[stopped]"),
            "stopped messages must be excluded"
        );
        assert!(
            text.contains("valid content to recall"),
            "valid messages must be included"
        );
    }

    #[tokio::test]
    async fn fetch_cross_session_filters_below_threshold() {
        let mock = MockMemoryBackend {
            session_summaries: vec![
                MemSessionSummary {
                    summary_text: "high relevance session".to_string(),
                    score: 0.9,
                },
                MemSessionSummary {
                    summary_text: "low relevance session".to_string(),
                    score: 0.2,
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.conversation_id = Some(1);
        view.cross_session_score_threshold = 0.5;
        let tc = NaiveTokenCounter;
        let result = fetch_cross_session(&view, "query", 1000, &tc)
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        let text = msg
            .parts
            .iter()
            .find_map(|p| {
                if let zeph_llm::provider::MessagePart::CrossSession { text } = p {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        assert!(
            text.contains("high relevance"),
            "high score must be included"
        );
        assert!(
            !text.contains("low relevance"),
            "low score must be filtered out"
        );
    }

    #[tokio::test]
    async fn fetch_document_rag_skips_empty_chunks() {
        let mock = MockMemoryBackend {
            document_chunks: vec![
                MemDocumentChunk {
                    text: String::new(),
                }, // empty — must be skipped
                MemDocumentChunk {
                    text: "real content here".to_string(),
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.document_config.rag_enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_document_rag(&view, "query", 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(msg.content.contains("real content here"));
        // empty chunk text should not produce an empty line before prefix
        assert!(!msg.content.contains("\n\n\n"));
    }

    #[tokio::test]
    async fn fetch_graph_facts_sanitizes_injection_payloads() {
        // I3: newlines and angle brackets are replaced with spaces
        let mock = MockMemoryBackend {
            graph_facts: vec![zeph_common::memory::MemGraphFact {
                fact: "fact with <script>alert(1)</script> and\nnewline".to_string(),
                confidence: 0.8,
                activation_score: None,
                neighbors: vec![],
                provenance_snippet: None,
                trust: zeph_common::trust_level::TurnContextTrust::Trusted,
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(
            !msg.content.contains('<'),
            "angle brackets must be sanitized"
        );
        // The formatter adds trailing \n to each line, but embedded \n in fact text is replaced
        // with spaces. Verify no double-newline sequences exist (would indicate unsanitized \n).
        assert!(
            !msg.content.contains("\n\n"),
            "embedded newlines must be sanitized, no double-newline sequences expected"
        );
    }

    #[tokio::test]
    async fn fetch_reasoning_strategies_sanitizes_injection_payloads() {
        // I3: newlines and angle brackets are replaced with spaces in strategy summaries
        let mock = MockMemoryBackend {
            reasoning_strategies: vec![MemReasoningStrategy {
                id: "s1".to_string(),
                outcome: "success".to_string(),
                summary: "strategy with <b>bold</b> and\nnewline".to_string(),
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.reasoning_config.enabled = true;
        let tc = NaiveTokenCounter;
        let (result, _handle) = fetch_reasoning_strategies(&view, "query", 1000, 3, &tc)
            .await
            .unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(
            !msg.content.contains('<'),
            "angle brackets must be sanitized in strategy summaries"
        );
    }

    // ── budget truncation (CR-1) ──────────────────────────────────────────────

    #[tokio::test]
    async fn fetch_persona_facts_truncates_at_budget() {
        let tc = NaiveTokenCounter;
        // Tight budget: fits prefix + exactly 1 fact line, second must be omitted.
        let first_line = "[pref] brief\n";
        let budget = tc.count_tokens(crate::slot::PERSONA_PREFIX) + tc.count_tokens(first_line);
        let mock = MockMemoryBackend {
            persona_facts: vec![
                MemPersonaFact {
                    category: "pref".to_string(),
                    content: "brief".to_string(),
                },
                MemPersonaFact {
                    category: "lang".to_string(),
                    content: "english".to_string(),
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.persona_config.enabled = true;
        let result = fetch_persona_facts(&view, budget, &tc).await.unwrap();
        let msg = result.unwrap();
        assert!(msg.content.contains("brief"), "first fact must be included");
        assert!(
            !msg.content.contains("english"),
            "second fact must be truncated by budget"
        );
    }

    #[tokio::test]
    async fn fetch_semantic_recall_truncates_at_budget() {
        let tc = NaiveTokenCounter;
        // Tight budget: fits prefix + exactly 1 recall entry, second must be omitted.
        let first_entry = "- [user] first message\n";
        let budget = tc.count_tokens(RECALL_PREFIX) + tc.count_tokens(first_entry);
        let mock = MockMemoryBackend {
            recalled: vec![
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "first message".to_string(),
                    score: 0.95,
                },
                MemRecalledMessage {
                    role: "user".to_string(),
                    content: "second message that should be truncated".to_string(),
                    score: 0.80,
                },
            ],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let (msg, _) = fetch_semantic_recall(&view, "query", budget, &tc, None)
            .await
            .unwrap();
        assert!(msg.is_some());
        let text = msg
            .unwrap()
            .parts
            .iter()
            .find_map(|p| {
                if let zeph_llm::provider::MessagePart::Recall { text } = p {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        assert!(
            text.contains("first message"),
            "first entry must be included"
        );
        assert!(
            !text.contains("second message"),
            "second entry must be truncated by budget"
        );
    }

    // ── graph trust labelling (#6967) ────────────────────────────────────────

    fn graph_fact_with_trust(
        trust: zeph_common::trust_level::TurnContextTrust,
        neighbor_trust: zeph_common::trust_level::TurnContextTrust,
    ) -> zeph_common::memory::MemGraphFact {
        zeph_common::memory::MemGraphFact {
            fact: "head fact".to_string(),
            confidence: 0.9,
            activation_score: None,
            neighbors: vec![zeph_common::memory::MemGraphNeighbor {
                fact: "neighbor fact".to_string(),
                confidence: 0.7,
                trust: neighbor_trust,
            }],
            provenance_snippet: None,
            trust,
        }
    }

    async fn render_graph_fact(fact: zeph_common::memory::MemGraphFact) -> String {
        let mock = MockMemoryBackend {
            graph_facts: vec![fact],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        fetch_graph_facts(&view, "test", 1000, &tc)
            .await
            .unwrap()
            .unwrap()
            .content
    }

    #[tokio::test]
    async fn graph_facts_label_untrusted_tiers_on_head_and_neighbor() {
        use zeph_common::trust_level::TurnContextTrust as T;
        let text = render_graph_fact(graph_fact_with_trust(
            T::ExternalUntrusted,
            T::LocalUntrusted,
        ))
        .await;
        assert!(
            text.contains("- head fact (confidence: 0.90, trust: external_untrusted)"),
            "{text}"
        );
        assert!(
            text.contains("~ neighbor fact (confidence: 0.70, trust: local_untrusted)"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn graph_facts_omit_label_for_trusted_tier() {
        use zeph_common::trust_level::TurnContextTrust as T;
        let text = render_graph_fact(graph_fact_with_trust(T::Trusted, T::Trusted)).await;
        assert!(text.contains("- head fact (confidence: 0.90)\n"), "{text}");
        assert!(
            text.contains("~ neighbor fact (confidence: 0.70)\n"),
            "{text}"
        );
        assert!(!text.contains("trust:"), "{text}");
    }

    // ── provenance_snippet sanitization (CR-2 test) ───────────────────────────

    #[tokio::test]
    async fn fetch_graph_facts_sanitizes_provenance_snippet() {
        use zeph_common::memory::MemGraphNeighbor;
        let mock = MockMemoryBackend {
            graph_facts: vec![zeph_common::memory::MemGraphFact {
                fact: "safe fact".to_string(),
                confidence: 0.9,
                activation_score: None,
                neighbors: vec![MemGraphNeighbor {
                    fact: "neighbor".to_string(),
                    confidence: 0.7,
                    trust: zeph_common::trust_level::TurnContextTrust::Trusted,
                }],
                provenance_snippet: Some("source with <injection>\nand newline".to_string()),
                trust: zeph_common::trust_level::TurnContextTrust::Trusted,
            }],
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.graph_config.enabled = true;
        view.graph_config.spreading_activation.recall_timeout_ms = 5000;
        let tc = NaiveTokenCounter;
        let result = fetch_graph_facts(&view, "test", 1000, &tc).await.unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert!(
            !msg.content.contains('<'),
            "angle brackets in provenance_snippet must be sanitized"
        );
        assert!(
            !msg.content.contains("\n\n"),
            "newlines in provenance_snippet must be sanitized"
        );
        assert!(
            msg.content.contains("[source:"),
            "provenance snippet must be rendered"
        );
    }

    // ── timeout guard (#5481) ─────────────────────────────────────────────────
    //
    // Uses `start_paused = true` so the mock's artificial delay and the fetcher's
    // internal `tokio::time::timeout` race on tokio's virtual clock: since nothing
    // else is runnable, the executor auto-advances straight to the earlier deadline
    // (the 1s `MEMORY_FETCH_TIMEOUT_MS`), so the test resolves instantly in real time.

    #[tokio::test(start_paused = true)]
    async fn fetch_persona_facts_degrades_to_empty_on_timeout() {
        let mock = MockMemoryBackend {
            persona_facts: vec![MemPersonaFact {
                category: "pref".to_string(),
                content: "would have been returned".to_string(),
            }],
            delay: Some(std::time::Duration::from_millis(
                MEMORY_FETCH_TIMEOUT_MS + 1000,
            )),
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.persona_config.enabled = true;
        let tc = NaiveTokenCounter;
        let result = fetch_persona_facts(&view, 1000, &tc).await;
        assert!(
            result.is_ok(),
            "timeout must degrade gracefully, not propagate as an error: {result:?}"
        );
        assert!(
            result.unwrap().is_none(),
            "timed-out fetch must yield no message, not the stale backend data"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_semantic_recall_degrades_to_empty_on_timeout() {
        let mock = MockMemoryBackend {
            recalled: vec![MemRecalledMessage {
                role: "user".to_string(),
                content: "would have been returned".to_string(),
                score: 0.95,
            }],
            delay: Some(std::time::Duration::from_millis(
                MEMORY_FETCH_TIMEOUT_MS + 1000,
            )),
            ..Default::default()
        };
        let mut view = mock_view(mock);
        view.recall_limit = 10;
        let tc = NaiveTokenCounter;
        let result = fetch_semantic_recall(&view, "query", 1000, &tc, None).await;
        assert!(
            result.is_ok(),
            "timeout must degrade gracefully, not propagate as an error: {result:?}"
        );
        let (msg, score) = result.unwrap();
        assert!(msg.is_none(), "timed-out recall must yield no message");
        assert!(score.is_none(), "timed-out recall must yield no score");
    }

    // ── append_budgeted_lines (#5482 shared helper) ───────────────────────────

    #[test]
    fn append_budgeted_lines_empty_input_returns_none() {
        let tc = NaiveTokenCounter;
        let result = append_budgeted_lines(
            "t",
            "prefix\n",
            std::iter::empty(),
            1000,
            &tc,
            &ItemKeys::default(),
        );
        assert!(result.is_none());
    }

    #[test]
    fn append_budgeted_lines_all_items_fit() {
        let tc = NaiveTokenCounter;
        let lines = vec![
            "one\n".to_string(),
            "two\n".to_string(),
            "three\n".to_string(),
        ];
        let result = append_budgeted_lines(
            "t",
            "prefix\n",
            lines.into_iter(),
            1000,
            &tc,
            &ItemKeys::default(),
        )
        .unwrap();
        assert!(result.starts_with("prefix\n"));
        assert!(result.contains("one"));
        assert!(result.contains("two"));
        assert!(result.contains("three"));
    }

    #[test]
    fn append_budgeted_lines_truncates_at_budget() {
        let tc = NaiveTokenCounter;
        let prefix = "prefix\n";
        let first = "one\n";
        // Budget fits prefix + exactly the first line; the second must be dropped.
        let budget = tc.count_tokens(prefix) + tc.count_tokens(first);
        let lines = vec![first.to_string(), "two extra words here\n".to_string()];
        let result = append_budgeted_lines(
            "t",
            prefix,
            lines.into_iter(),
            budget,
            &tc,
            &ItemKeys::default(),
        )
        .unwrap();
        assert!(result.contains("one"), "first line must fit in budget");
        assert!(
            !result.contains("two extra words"),
            "second line must be truncated by budget"
        );
    }

    #[test]
    fn append_budgeted_lines_zero_budget_returns_none() {
        let tc = NaiveTokenCounter;
        let lines = vec!["one\n".to_string()];
        let result = append_budgeted_lines(
            "t",
            "prefix\n",
            lines.into_iter(),
            0,
            &tc,
            &ItemKeys::default(),
        );
        assert!(result.is_none(), "no line can fit within a zero budget");
    }

    #[test]
    fn append_budgeted_lines_skips_excluded_items_and_spends_budget_on_new_ones() {
        let tc = NaiveTokenCounter;
        let seen = ItemKeys::key("t", "old item words\n");
        let keys = ItemKeys::new([seen].into_iter().collect());
        let prefix = "prefix\n";
        let budget = tc.count_tokens(prefix) + tc.count_tokens("new item\n");
        let lines = vec!["old item words\n".to_string(), "new item\n".to_string()];
        let result =
            append_budgeted_lines("t", prefix, lines.into_iter(), budget, &tc, &keys).unwrap();
        assert!(
            !result.contains("old item"),
            "excluded item must be skipped"
        );
        assert!(
            result.contains("new item"),
            "freed budget must go to the new item"
        );
        assert_eq!(keys.take_emitted(), vec![ItemKeys::key("t", "new item\n")]);
    }

    #[test]
    fn append_budgeted_lines_returns_none_when_every_item_is_excluded() {
        let tc = NaiveTokenCounter;
        let seen = ItemKeys::key("t", "one\n");
        let keys = ItemKeys::new([seen].into_iter().collect());
        let lines = vec!["one\n".to_string()];
        assert!(
            append_budgeted_lines("t", "prefix\n", lines.into_iter(), 1000, &tc, &keys).is_none()
        );
        assert_eq!(keys.take_emitted(), Vec::new());
    }

    #[test]
    fn item_keys_are_scoped_by_source() {
        assert_ne!(ItemKeys::key("recall", "x"), ItemKeys::key("summary", "x"));
        assert_eq!(ItemKeys::key("recall", "x"), ItemKeys::key("recall", "x"));
    }

    #[test]
    fn item_keys_discard_forgets_one_source_only() {
        let keys = ItemKeys::default();
        assert!(keys.admit("recall", "a"));
        assert!(keys.admit("summary", "b"));
        keys.discard("recall");
        assert_eq!(keys.take_emitted(), vec![ItemKeys::key("summary", "b")]);
    }
}
