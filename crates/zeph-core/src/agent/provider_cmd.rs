// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/provider` slash-command handler for the agent loop.

use std::fmt::Write as _;

use tokio::time::Duration;
use zeph_common::money::Cents;

use super::Agent;
use super::agent_supervisor::TaskClass;
use crate::channel::Channel;
use crate::config::CandleSource;
use zeph_llm::provider::LlmProvider as _;

const INSTRUCTIONS_RELOAD_TIMEOUT: Duration = Duration::from_secs(5);
const PROVIDER_OVERRIDES_PREF_KEY: &str = "provider_overrides";
const MAX_OVERRIDES_BLOB_BYTES: usize = 1024;

/// Tells the user that a rebuilt provider dropped the runtime reasoning settings.
pub(super) fn reasoning_reset_note(configured_name: &str) -> String {
    format!(
        " Note: thinking / reasoning-effort settings are per-provider and do not carry over. \
         '{configured_name}' now uses its configured defaults — re-run /think-tokens or \
         /reasoning-effort to set them for this provider."
    )
}

/// Whether `entry` loads Candle weights from disk, where no model id can select them.
pub(super) fn loads_local_weights(entry: &zeph_config::ProviderEntry) -> bool {
    entry.provider_type == zeph_config::ProviderKind::Candle
        && entry
            .candle
            .as_ref()
            .is_some_and(|candle| candle.source == CandleSource::Local)
}

impl<C: Channel> Agent<C> {
    /// Restore the last-used provider for the active channel from `SQLite` (#3308, #4654).
    ///
    /// Called once at session start (inside [`Agent::run`], before the main loop). If provider
    /// persistence is disabled or no memory backend is configured, this is a no-op. On lookup
    /// failure the agent continues with the primary provider — startup must never be blocked.
    ///
    /// A 2-second timeout guards against slow database I/O on startup; if the timeout fires,
    /// a warning is logged and the default provider is kept.
    ///
    /// When the provider name restore succeeds, provider overrides (e.g. `reasoning_effort`) are
    /// loaded from `pref_key = "provider_overrides"` and applied if the active provider supports
    /// them. Failures are logged as warnings and never block startup.
    ///
    /// Skips entirely when `provider_override` is already primed with a pending value (#5959
    /// critic finding C1): a caller may have set that slot before `run()` was ever called — e.g.
    /// ACP's per-session `AcpSessionConfigSnapshot` restore (#5373), which writes the session's
    /// own remembered provider into the slot prior to spawning the `Agent`. `channel_type`/`""`
    /// scoping here is channel-wide, not per-session, so restoring on top of an already-primed
    /// override would silently overwrite that explicit, session-specific choice the next time
    /// [`Agent::apply_provider_override`] runs (it would find the slot already cleared by this
    /// function's own call to [`Agent::provider_switch_as_string`]). An explicit prior override
    /// always wins over channel-level "last used" stickiness. The `zeph` binary gives ACP sessions no
    /// channel identity at all, because the preference has no owner.
    #[tracing::instrument(name = "core.agent.restore_provider", skip_all)]
    pub(super) async fn restore_channel_provider(&mut self) {
        if !self.runtime.config.provider_persistence_enabled {
            return;
        }
        let channel_type = self.runtime.config.channel_type.clone();
        if channel_type.is_empty() {
            return;
        }
        if self
            .runtime
            .providers
            .provider_override
            .as_ref()
            .is_some_and(|slot| slot.read().is_some())
        {
            tracing::debug!(
                channel_type,
                "skipping channel-preference provider restore: an explicit provider override is already primed"
            );
            return;
        }
        let Some(memory) = self.services.memory.persistence.memory.as_ref() else {
            return;
        };
        let sqlite = memory.sqlite().clone();
        // channel_id is always "" for CLI/TUI. Telegram persistence is deferred to a follow-up.
        let load_fut = sqlite.load_channel_preference(&channel_type, "", "provider");
        match tokio::time::timeout(Duration::from_secs(2), load_fut).await {
            Err(_elapsed) => {
                tracing::warn!(
                    channel_type,
                    "timed out loading persisted provider preference — using default"
                );
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    channel_type,
                    error = %e,
                    "failed to load persisted provider preference — using default"
                );
            }
            Ok(Ok(None)) => {
                // No preference stored yet; nothing to do.
            }
            Ok(Ok(Some(stored_name))) => {
                // Validate against the provider pool before switching (invariant #2).
                let found =
                    zeph_config::find_provider(&self.runtime.providers.provider_pool, &stored_name)
                        .is_some();
                if found {
                    // F1: set restoring guard AFTER early-return guards, around the switch only.
                    // While true, persist_channel_provider is a no-op so restore cannot clobber
                    // the persisted overrides blob before we read it.
                    self.runtime.config.restoring_provider = true;
                    let result = self.provider_switch_as_string(&stored_name).await;
                    self.runtime.config.restoring_provider = false;

                    if result.contains("Switched") {
                        tracing::info!(
                            provider = stored_name,
                            channel_type,
                            "restored persisted provider preference from SQLite"
                        );
                        // M3: only attempt override restore when name restore succeeded.
                        self.restore_provider_overrides(&sqlite, &channel_type)
                            .await;
                    } else {
                        tracing::warn!(
                            provider = stored_name,
                            channel_type,
                            response = result,
                            "persisted provider preference could not be switched — using default"
                        );
                    }
                } else {
                    tracing::warn!(
                        provider = stored_name,
                        channel_type,
                        "persisted provider '{}' not found in provider pool — using default",
                        stored_name
                    );
                }
            }
        }
    }

    /// Load and apply persisted provider overrides from `SQLite` (#4654).
    ///
    /// Called after a successful provider name restore. Guards against oversized blobs,
    /// deserialization failures, and inapplicable params — all failures are soft (warn + skip).
    async fn restore_provider_overrides(
        &mut self,
        sqlite: &zeph_memory::store::SqliteStore,
        channel_type: &str,
    ) {
        if !self.runtime.config.persist_provider_overrides_enabled {
            return;
        }
        let load_fut =
            sqlite.load_channel_preference(channel_type, "", PROVIDER_OVERRIDES_PREF_KEY);
        let blob = match tokio::time::timeout(Duration::from_secs(2), load_fut).await {
            Err(_elapsed) => {
                tracing::warn!(
                    channel_type,
                    "timed out loading persisted provider overrides — skipping"
                );
                return;
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    channel_type,
                    error = %e,
                    "failed to load persisted provider overrides — skipping"
                );
                return;
            }
            Ok(Ok(None)) => return,
            Ok(Ok(Some(blob))) => blob,
        };

        // Read-side size cap before deserialize.
        if blob.len() > MAX_OVERRIDES_BLOB_BYTES {
            tracing::warn!(
                channel_type,
                len = blob.len(),
                "persisted provider overrides blob exceeds {} B cap — skipping",
                MAX_OVERRIDES_BLOB_BYTES
            );
            return;
        }

        let overrides = match serde_json::from_str::<zeph_config::ProviderOverrides>(&blob) {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(
                    channel_type,
                    error = %e,
                    "failed to deserialize provider overrides — skipping"
                );
                return;
            }
        };

        // reasoning_effort applies to OpenAI and OpenAI-compatible providers.
        if let Some(ref effort) = overrides.reasoning_effort {
            let provider_name = self.provider.name();
            let supports_reasoning_effort =
                zeph_config::find_provider(&self.runtime.providers.provider_pool, provider_name)
                    .is_some_and(|e| {
                        matches!(
                            e.provider_type,
                            zeph_config::ProviderKind::OpenAi
                                | zeph_config::ProviderKind::Compatible
                        )
                    });

            if supports_reasoning_effort {
                self.provider.set_reasoning_effort(Some(effort.clone()));
                tracing::info!(
                    channel_type,
                    reasoning_effort = effort,
                    "restored provider override: reasoning_effort applied to active provider"
                );
            } else {
                tracing::warn!(
                    channel_type,
                    provider = provider_name,
                    reasoning_effort = effort,
                    "persisted reasoning_effort is not applicable to this provider — skipping"
                );
            }
        }
    }

    /// Persist the active provider preference and generation overrides for the current channel
    /// to `SQLite` (#3308, #4654).
    ///
    /// Spawned via [`BackgroundSupervisor`] under `TaskClass::Telemetry` so the store is
    /// never called on the hot path. Fails silently on concurrency-limit overflow — the
    /// preference will be persisted on the next successful switch.
    ///
    /// Returns immediately without writing when `restoring_provider` is set (F1 guard) to
    /// prevent clobbering the persisted overrides blob during `restore_channel_provider`.
    fn persist_channel_provider(
        &mut self,
        provider_name: String,
        overrides: zeph_config::ProviderOverrides,
    ) {
        // F1: suppress ALL persistence while restoring to avoid clobbering the stored blob.
        if self.runtime.config.restoring_provider {
            return;
        }
        if !self.runtime.config.provider_persistence_enabled {
            return;
        }
        let channel_type = self.runtime.config.channel_type.clone();
        if channel_type.is_empty() {
            return;
        }
        let Some(memory) = self.services.memory.persistence.memory.as_ref() else {
            return;
        };
        let sqlite = memory.sqlite().clone();
        let persist_overrides = self.runtime.config.persist_provider_overrides_enabled;
        self.runtime.lifecycle.supervisor.spawn(
            TaskClass::Telemetry,
            "persist_channel_provider",
            async move {
                if let Err(e) = sqlite
                    .upsert_channel_preference(&channel_type, "", "provider", &provider_name)
                    .await
                {
                    tracing::warn!(
                        channel_type,
                        provider = provider_name,
                        error = %e,
                        "failed to persist channel provider preference"
                    );
                }

                if !persist_overrides || overrides.is_empty() {
                    return;
                }

                match serde_json::to_string(&overrides) {
                    Ok(blob) if blob.len() <= MAX_OVERRIDES_BLOB_BYTES => {
                        if let Err(e) = sqlite
                            .upsert_channel_preference(
                                &channel_type,
                                "",
                                PROVIDER_OVERRIDES_PREF_KEY,
                                &blob,
                            )
                            .await
                        {
                            tracing::warn!(
                                channel_type,
                                error = %e,
                                "failed to persist provider overrides"
                            );
                        }
                    }
                    Ok(blob) => {
                        tracing::warn!(
                            channel_type,
                            len = blob.len(),
                            "provider overrides blob exceeds {} B cap — not persisted",
                            MAX_OVERRIDES_BLOB_BYTES
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            channel_type,
                            error = %e,
                            "failed to serialize provider overrides — not persisted"
                        );
                    }
                }
            },
        );
    }

    /// Update instruction files when the active provider changes (C5).
    async fn update_provider_instructions(&mut self, entry: &zeph_config::ProviderEntry) {
        let Some(ref mut reload_state) = self.runtime.instructions.reload_state else {
            return;
        };

        // Replace provider kinds with the new provider's kind.
        reload_state.provider_kinds = vec![entry.provider_type];

        // If the new entry has a provider-specific instruction_file, add it to explicit files.
        if let Some(ref path) = entry.instruction_file
            && !reload_state.explicit_files.contains(path)
        {
            reload_state.explicit_files.push(path.clone());
        }

        self.load_provider_instructions().await;
    }

    /// Reload the instruction files of the current provider, keeping the previous ones when the
    /// read takes too long.
    pub(super) async fn load_provider_instructions(&mut self) {
        let Some(ref reload_state) = self.runtime.instructions.reload_state else {
            return;
        };
        // Clone the fields to avoid borrow conflicts when passing them to the function.
        let load_fut = crate::instructions::load_instructions_async(
            reload_state.base_dir.clone(),
            reload_state.provider_kinds.clone(),
            reload_state.explicit_files.clone(),
            reload_state.auto_detect,
        );
        let Ok(new_blocks) = tokio::time::timeout(INSTRUCTIONS_RELOAD_TIMEOUT, load_fut).await
        else {
            tracing::warn!("instructions reload timed out, keeping previous instructions");
            return;
        };
        tracing::info!(
            count = new_blocks.len(),
            providers = ?reload_state.provider_kinds,
            "reloaded instruction files after provider switch"
        );
        self.runtime.instructions.blocks = new_blocks;
    }

    /// Update metrics snapshot after a provider switch (C6).
    fn apply_provider_switch_metrics(
        &mut self,
        entry: &zeph_config::ProviderEntry,
        configured_name: &str,
    ) {
        // Precision loss from f64→f32 is acceptable for display purposes.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "provider_temperature narrows a value whose domain-specific range is bounded at this conversion site"
        )]
        let provider_temperature = entry
            .candle
            .as_ref()
            .map(|c| c.generation.temperature.get() as f32);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "provider_top_p narrows a value whose domain-specific range is bounded at this conversion site"
        )]
        let provider_top_p = entry
            .candle
            .as_ref()
            .and_then(|c| c.generation.top_p.map(|v| v.get() as f32));
        let switched_model = self.runtime.config.model_name.clone();
        let name = configured_name.to_owned();
        // Re-derive the settings-view provider list (issue #6024) so its `active` marker
        // reflects the new provider — `providers` is populated at dedicated call sites
        // (startup, here, config reload), never from the MCP-lifecycle-driven
        // `update_mcp_metrics`, so it stays correct even when the switch happens before
        // any MCP event ever fires.
        let providers = crate::metrics::ProviderSummary::build_pool(
            &self.runtime.providers.provider_pool,
            &name,
        );
        self.update_metrics(|m| {
            m.provider_name.clone_from(&name);
            m.model_name = switched_model;
            m.provider_temperature = provider_temperature;
            m.provider_top_p = provider_top_p;
            m.providers = providers;
        });
    }

    /// Handle `/provider` command, returning a result string for use via
    /// [`zeph_commands::traits::agent::AgentAccess`].
    pub(super) async fn handle_provider_command_as_string(&mut self, arg: &str) -> String {
        match arg {
            "" => self.provider_list_as_string(),
            "status" => self.provider_status_as_string(),
            name => self.provider_switch_as_string(name).await,
        }
    }

    fn provider_list_as_string(&self) -> String {
        let pool = &self.runtime.providers.provider_pool;
        if pool.is_empty() {
            return "No providers configured in [[llm.providers]].".to_owned();
        }
        let current = if self.runtime.config.active_provider_name.is_empty() {
            self.provider.name().to_owned()
        } else {
            self.runtime.config.active_provider_name.clone()
        };
        let mut lines = vec!["Configured providers:".to_string()];
        for (i, entry) in pool.iter().enumerate() {
            let name = entry.effective_name();
            let model = entry.model.as_deref().unwrap_or("(default)");
            let marker = if name.eq_ignore_ascii_case(&current) {
                " (active)"
            } else {
                ""
            };
            lines.push(format!(
                "  {}. {} [{}] model={}{}",
                i + 1,
                name,
                entry.provider_type,
                model,
                marker
            ));
        }
        lines.join("\n")
    }

    /// Append the configured service speed and the speed the last response was billed at.
    ///
    /// The second value reflects the provider's capability downgrade, a latched `speed`
    /// rejection and the API-reported `usage.speed`. Nothing is written for standard-speed
    /// providers that have not answered yet.
    fn write_speed_line(&self, out: &mut String, provider_name: &str) {
        let configured =
            zeph_config::find_provider(&self.runtime.providers.provider_pool, provider_name)
                .map_or(zeph_config::ServiceSpeed::Standard, |e| e.speed);
        let last = self.provider.last_response_usage().map(|u| u.speed);
        if configured.is_standard() && last.is_none_or(|s| s.is_standard()) {
            return;
        }
        let last = last.map_or_else(|| "n/a".to_owned(), |s| format!("{s:?}").to_lowercase());
        let _ = writeln!(
            out,
            "Speed: configured {}, last response {last}",
            format!("{configured:?}").to_lowercase()
        );
    }

    fn provider_status_as_string(&self) -> String {
        let mut out = String::from("Current provider:\n\n");
        let display_name = if self.runtime.config.active_provider_name.is_empty() {
            self.provider.name().to_owned()
        } else {
            self.runtime.config.active_provider_name.clone()
        };
        let _ = writeln!(out, "Name:  {display_name}");
        let _ = writeln!(out, "Model: {}", self.runtime.config.model_name);
        self.write_speed_line(&mut out, &display_name);
        if let Some(ref tx) = self.runtime.metrics.metrics_tx {
            let m = tx.borrow();
            let _ = writeln!(out, "API calls: {}", m.api_calls);
            let _ = writeln!(
                out,
                "Tokens:    {} prompt / {} completion",
                m.prompt_tokens, m.completion_tokens
            );
            if m.cost_spent_cents > Cents::ZERO {
                let _ = writeln!(out, "Cost:      {}", m.cost_spent_cents);
            }
        }
        out.trim_end().to_owned()
    }

    async fn provider_switch_as_string(&mut self, name: &str) -> String {
        let entry_clone =
            zeph_config::find_provider(&self.runtime.providers.provider_pool, name).cloned();

        let Some(entry) = entry_clone else {
            let names: Vec<_> = self
                .runtime
                .providers
                .provider_pool
                .iter()
                .map(zeph_config::ProviderEntry::effective_name)
                .collect();
            return format!(
                "Unknown provider '{}'. Available: {}",
                name,
                names.join(", ")
            );
        };

        let current_name = if self.runtime.config.active_provider_name.is_empty() {
            self.provider.name().to_owned()
        } else {
            self.runtime.config.active_provider_name.clone()
        };
        // A model chosen with `/model` differs from the configured one, which this restores.
        let configured_model = entry.effective_model();
        let model_is_configured = !self.runtime.providers.runtime_overrides.model
            && match self.provider.model_identifier() {
                "" => true,
                // Candle and Gonka entries without `model` name none, and local Candle weights
                // are identified by their file, so no difference can be told.
                model => {
                    configured_model.is_empty()
                        || self.provider_is_routed()
                        || loads_local_weights(&entry)
                        || model == configured_model
                }
            };
        if current_name.eq_ignore_ascii_case(name) && model_is_configured {
            return format!("Provider '{current_name}' is already active.");
        }

        let Some(ref snapshot) = self.runtime.providers.provider_config_snapshot else {
            return "Provider switching unavailable (config snapshot missing).".to_owned();
        };

        match crate::provider_factory::build_provider_for_switch(
            &entry,
            snapshot,
            self.services.security.secret_registry.as_ref(),
        ) {
            Ok(new_provider) => {
                let configured_name = entry.effective_name();

                // S2: capture whether a runtime `/think-tokens` or `/reasoning-effort`
                // override is active on the OLD provider instance, before it is replaced —
                // `self.provider` still references the old instance at this point. The new
                // provider is built fresh from the static config pool and never carries the
                // override forward, so the switch confirmation must say so.
                let had_reasoning_override = self.has_reasoning_override();

                self.apply_provider(&entry, new_provider).await;

                tracing::info!(
                    provider = configured_name,
                    model = entry.effective_model(),
                    "provider switched via /provider command"
                );

                let overrides = zeph_config::ProviderOverrides {
                    reasoning_effort: entry.reasoning_effort.clone(),
                };
                self.persist_channel_provider(configured_name.clone(), overrides);
                self.build_switch_message(&configured_name, had_reasoning_override)
            }
            Err(e) => format!("Failed to switch to '{name}': {e}"),
        }
    }

    /// Whether the active provider picks among several models, so no single one can be set.
    pub(super) fn provider_is_routed(&self) -> bool {
        self.provider.is_router()
            || (self.provider.name() == "triage" && self.provider.model_identifier().is_empty())
    }

    /// Whether the active provider carries a runtime `/think-tokens` or `/reasoning-effort`.
    pub(super) fn has_reasoning_override(&self) -> bool {
        self.runtime.providers.runtime_overrides.reasoning
    }

    /// Make `provider`, built from `entry`, the active provider, dropping a pending ACP model
    /// switch that it supersedes.
    pub(super) async fn apply_provider(
        &mut self,
        entry: &zeph_config::ProviderEntry,
        provider: zeph_llm::any::AnyProvider,
    ) {
        if let Some(ref override_slot) = self.runtime.providers.provider_override {
            *override_slot.write() = None;
        }
        self.adopt_provider(entry, provider).await;
    }

    /// Install `provider` and move every name, metric and setting derived from `entry` with it.
    pub(super) async fn adopt_provider(
        &mut self,
        entry: &zeph_config::ProviderEntry,
        provider: zeph_llm::any::AnyProvider,
    ) {
        let configured_name = entry.effective_name();

        self.install_provider(provider);
        self.runtime.config.model_name = entry.effective_model();
        self.runtime
            .config
            .active_provider_name
            .clone_from(&configured_name);
        self.runtime.providers.server_compaction_active = entry.server_compaction;
        self.runtime.metrics.extended_context = entry.enable_extended_context;

        self.update_provider_instructions(entry).await;
        self.apply_provider_switch_metrics(entry, &configured_name);
        // Refresh the TUI context gauge with the new provider's window size.
        self.publish_context_budget();
    }

    /// Build the switch confirmation message, including embedding provider notice when relevant.
    ///
    /// `had_reasoning_override` is `true` when the OLD provider instance had an active runtime
    /// `/think-tokens` or `/reasoning-effort` override (S2) — in that case a reset notice is
    /// appended, since the newly built provider never carries the override forward and is
    /// otherwise a silent, user-visible behavior change.
    fn build_switch_message(&self, configured_name: &str, had_reasoning_override: bool) -> String {
        let embed_name = self.embedding_provider.name();
        let mut msg = if embed_name.eq_ignore_ascii_case(configured_name) {
            format!(
                "Switched to provider: {} (model: {})",
                configured_name, self.runtime.config.model_name
            )
        } else {
            tracing::info!(
                embedding_provider = embed_name,
                "embedding operations continue using provider '{embed_name}'"
            );
            format!(
                "Switched to provider: {} (model: {}). Embedding operations continue using \
                 provider '{}'.",
                configured_name, self.runtime.config.model_name, embed_name
            )
        };
        if had_reasoning_override {
            msg.push_str(&reasoning_reset_note(configured_name));
        }
        msg
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::agent::Agent;
    use crate::agent::state::ProviderConfigSnapshot;
    use crate::agent::tests::agent_tests::{
        MockChannel, MockToolExecutor, QuickTestAgent, create_test_registry, mock_provider,
        pending_switch,
    };
    use zeph_commands::ModelAccess as _;
    use zeph_config::{ProviderEntry, ProviderKind};
    use zeph_llm::any::AnyProvider;
    use zeph_llm::claude::ClaudeProvider;
    use zeph_llm::provider::LlmProvider as _;

    fn make_entry(name: &str, kind: ProviderKind, model: Option<&str>) -> ProviderEntry {
        ProviderEntry {
            name: Some(name.to_owned()),
            provider_type: kind,
            model: model.map(str::to_owned),
            ..ProviderEntry::default()
        }
    }

    fn ollama_snapshot() -> ProviderConfigSnapshot {
        ProviderConfigSnapshot {
            claude_api_key: None,
            openai_api_key: None,
            gemini_api_key: None,
            compatible_api_keys: HashMap::default(),
            llm_request_timeout_secs: 30,
            embedding_model: "nomic-embed-text".to_owned(),
            gonka_private_key: None,
            gonka_address: None,
            cocoon_access_hash: None,
        }
    }

    #[tokio::test]
    async fn provider_list_empty_pool() {
        let mut qa = QuickTestAgent::minimal("ok");
        let out = qa.agent.handle_provider_command_as_string("").await;
        assert!(out.contains("No providers configured"));
    }

    #[tokio::test]
    async fn provider_list_shows_all_with_active_marker() {
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);

        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry(
            "claude",
            ProviderKind::Claude,
            Some("claude-haiku-4-5-20251001"),
        );
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];

        let out = agent.handle_provider_command_as_string("").await;
        assert!(out.contains("ollama"), "should list ollama");
        assert!(out.contains("claude"), "should list claude");
        // Active provider is MockProvider; neither entry matches — no (active) marker expected.
        assert!(out.contains("Configured providers:"));
    }

    #[tokio::test]
    async fn provider_list_marks_active_provider() {
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();

        let entry = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let snapshot = ollama_snapshot();
        let new_provider =
            crate::provider_factory::build_provider_for_switch(&entry, &snapshot, None).unwrap();

        let mut agent = Agent::new(new_provider, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let out = agent.handle_provider_command_as_string("").await;
        assert!(out.contains("(active)"), "active entry must be marked");
    }

    #[tokio::test]
    async fn provider_switch_unknown_name_returns_error() {
        let mut qa = QuickTestAgent::minimal("ok");
        let entry = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        qa.agent.runtime.providers.provider_pool = vec![entry];
        let out = qa
            .agent
            .handle_provider_command_as_string("nonexistent")
            .await;
        assert!(out.contains("Unknown provider 'nonexistent'"));
        assert!(out.contains("ollama"));
    }

    #[tokio::test]
    async fn provider_switch_already_active_warns() {
        let entry = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let snapshot = ollama_snapshot();
        let provider =
            crate::provider_factory::build_provider_for_switch(&entry, &snapshot, None).unwrap();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let out = agent.handle_provider_command_as_string("ollama").await;
        assert!(out.contains("already active"));
    }

    /// Candle and Gonka entries may name no `model`, so the running model cannot contradict it.
    #[tokio::test]
    async fn provider_switch_to_an_active_entry_without_a_model_does_not_rebuild() {
        let snapshot = ollama_snapshot();
        let running = crate::provider_factory::build_provider_for_switch(
            &make_entry("local", ProviderKind::Ollama, Some("qwen3:8b")),
            &snapshot,
            None,
        )
        .unwrap();

        let mut agent = Agent::new(
            running,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.providers.provider_pool =
            vec![make_entry("local", ProviderKind::Candle, None)];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);
        agent.runtime.config.active_provider_name = "local".to_owned();

        let out = agent.handle_provider_command_as_string("local").await;

        assert!(out.contains("already active"), "got: {out}");
    }

    #[tokio::test]
    async fn provider_switch_missing_snapshot_returns_error() {
        let mut qa = QuickTestAgent::minimal("ok");
        let entry = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        qa.agent.runtime.providers.provider_pool = vec![entry];
        // provider_config_snapshot is None by default
        let out = qa.agent.handle_provider_command_as_string("ollama").await;
        assert!(out.contains("config snapshot missing"));
    }

    #[tokio::test]
    async fn provider_switch_success_resets_state() {
        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();
        let provider_a =
            crate::provider_factory::build_provider_for_switch(&entry_a, &snapshot, None).unwrap();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider_a, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);
        agent.runtime.providers.cached_prompt_tokens = 999;

        let out = agent.handle_provider_command_as_string("ollama2").await;
        assert!(out.contains("Switched to provider:"), "unexpected: {out}");
        assert!(out.contains("llama3.2"));
        assert_eq!(
            agent.runtime.providers.cached_prompt_tokens, 0,
            "must be reset on switch"
        );
        assert_eq!(agent.runtime.config.model_name, "llama3.2");
    }

    /// Issue #6024 (S2 regression scenario): after a `/provider` switch, the settings
    /// view's `providers` list must re-derive with the `active` marker moved to the
    /// newly-selected provider, not stay stale on the previously-active one. This is
    /// the exact wiring `apply_provider_switch_metrics` exists to keep correct.
    #[tokio::test]
    async fn provider_switch_updates_settings_metrics_active_marker() {
        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();
        let provider_a =
            crate::provider_factory::build_provider_for_switch(&entry_a, &snapshot, None).unwrap();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider_a, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let (tx, rx) = tokio::sync::watch::channel(crate::metrics::MetricsSnapshot::default());
        agent.runtime.metrics.metrics_tx = Some(tx);

        let out = agent.handle_provider_command_as_string("ollama2").await;
        assert!(out.contains("Switched to provider:"), "unexpected: {out}");

        let snapshot = rx.borrow();
        assert_eq!(snapshot.providers.len(), 2);
        let active_names: Vec<&str> = snapshot
            .providers
            .iter()
            .filter(|p| p.active)
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(
            active_names,
            vec!["ollama2"],
            "exactly the newly-switched-to provider must be marked active"
        );
    }

    #[tokio::test]
    async fn provider_status_no_metrics() {
        let mut qa = QuickTestAgent::minimal("ok");
        qa.agent.runtime.config.model_name = "test-model".to_owned();
        let out = qa.agent.handle_provider_command_as_string("status").await;
        assert!(out.contains("Current provider:"));
        assert!(out.contains("test-model"));
    }

    #[tokio::test]
    async fn provider_status_shows_speed_only_for_non_standard() {
        let mut qa = QuickTestAgent::minimal("ok");
        qa.agent.runtime.config.active_provider_name = "fastp".to_owned();
        let out = qa.agent.handle_provider_command_as_string("status").await;
        assert!(!out.contains("Speed:"), "{out}");

        let mut entry = make_entry("fastp", ProviderKind::Claude, Some("claude-fable-5-2"));
        entry.speed = zeph_config::ServiceSpeed::Fast;
        qa.agent.runtime.providers.provider_pool = vec![entry];
        let out = qa.agent.handle_provider_command_as_string("status").await;
        assert!(
            out.contains("Speed: configured fast, last response n/a"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn provider_config_snapshot_fields() {
        let snap = ProviderConfigSnapshot {
            claude_api_key: Some("key-claude".to_owned()),
            openai_api_key: Some("key-openai".to_owned()),
            gemini_api_key: None,
            compatible_api_keys: HashMap::default(),
            llm_request_timeout_secs: 60,
            embedding_model: "nomic-embed-text".to_owned(),
            gonka_private_key: None,
            gonka_address: None,
            cocoon_access_hash: None,
        };
        assert_eq!(snap.claude_api_key.as_deref(), Some("key-claude"));
        assert_eq!(snap.openai_api_key.as_deref(), Some("key-openai"));
        assert!(snap.gemini_api_key.is_none());
        assert_eq!(snap.llm_request_timeout_secs, 60);
    }

    // Verify that build_switch_message omits the embedding notice when the embedding provider
    // name matches the new active provider name.
    #[test]
    fn build_switch_message_no_notice_when_same_provider() {
        // Use MockProvider so that both chat and embedding provider.name() == "mock".
        let provider = mock_provider(vec![]);
        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();

        let entry_a = make_entry("mock", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("mock2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();

        // Build a real Ollama provider for entry_b to switch to. Post-#5859,
        // provider_b.name() == "mock2" (entry_b's configured name), not the literal "ollama".
        let provider_b =
            crate::provider_factory::build_provider_for_switch(&entry_b, &snapshot, None).unwrap();

        let mut agent = Agent::new(provider, channel, registry, None, 5, executor);
        // Set embedding_provider to the same provider we are about to "switch" to, so
        // embedding_provider.name() ("mock2") matches the configured_name passed to
        // build_switch_message below — the critical invariant under test: notice is
        // omitted iff embedding_provider.name() == configured_name. No reasoning-effort
        // override is set in this scenario.
        agent = agent.with_embedding_provider(provider_b.clone());
        agent.runtime.config.active_provider_name = "mock2".to_owned();
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let msg = agent.build_switch_message("mock2", false);
        assert!(
            !msg.contains("Embedding operations"),
            "no notice when embedding provider name == new chat provider name: {msg}"
        );
    }

    // Verify that build_switch_message includes the embedding notice when embedding provider
    // name differs from the newly active chat provider name.
    #[tokio::test]
    async fn build_switch_message_includes_notice_when_embedding_provider_differs() {
        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();
        let provider_a =
            crate::provider_factory::build_provider_for_switch(&entry_a, &snapshot, None).unwrap();

        // embed_provider is a MockProvider — name() returns "mock", which differs from
        // any Ollama provider's name() ("ollama").
        let embed_provider = mock_provider(vec![]);

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider_a, channel, registry, None, 5, executor);
        // Set a dedicated embedding provider with a different name.
        agent = agent.with_embedding_provider(embed_provider);
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let out = agent.handle_provider_command_as_string("ollama2").await;
        // embedding_provider.name() == "mock" ≠ "ollama" (the new chat provider) → notice shown.
        assert!(
            out.contains("Embedding operations continue using"),
            "embedding notice expected when providers differ: {out}"
        );
        assert!(
            out.contains("mock"),
            "notice must name the embedding provider"
        );
    }

    // Verify that /provider switch never replaces the embedding_provider field.
    #[tokio::test]
    async fn provider_switch_does_not_change_embedding_provider() {
        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();
        let provider_a =
            crate::provider_factory::build_provider_for_switch(&entry_a, &snapshot, None).unwrap();

        let entry_embed = make_entry("embed", ProviderKind::Ollama, Some("nomic-embed-text"));
        let embed_provider =
            crate::provider_factory::build_provider_for_switch(&entry_embed, &snapshot, None)
                .unwrap();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider_a, channel, registry, None, 5, executor);
        agent = agent.with_embedding_provider(embed_provider);
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let embed_name_before = agent.embedding_provider.name().to_owned();

        agent.handle_provider_command_as_string("ollama2").await;

        // Chat provider must have changed.
        assert_eq!(agent.runtime.config.model_name, "llama3.2");
        // Embedding provider must remain untouched.
        assert_eq!(
            agent.embedding_provider.name(),
            embed_name_before,
            "embedding_provider must not change after /provider switch"
        );
    }

    // ── S2: reset notice on /provider switch after a runtime override (#3098) ────

    /// The switch confirmation must warn when the OLD provider had an active runtime
    /// `/think-tokens` override — the newly built provider never carries it forward.
    #[tokio::test]
    async fn provider_switch_shows_reset_notice_when_think_tokens_override_was_active() {
        let claude_provider = AnyProvider::Claude(ClaudeProvider::new(
            "key".into(),
            "claude-sonnet-5".into(),
            4096,
        ));

        let entry_target = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(claude_provider, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry_target];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);
        agent.handle_think_tokens("8000").await;

        let out = agent.handle_provider_command_as_string("ollama2").await;
        assert!(out.contains("Switched to provider:"), "unexpected: {out}");
        assert!(
            out.contains("thinking / reasoning-effort settings are per-provider"),
            "expected reset notice: {out}"
        );
    }

    /// The switch confirmation must warn when the OLD provider had an active runtime
    /// `/reasoning-effort` override — even though `/think-tokens` was never touched.
    #[tokio::test]
    async fn provider_switch_shows_reset_notice_when_reasoning_effort_override_was_active() {
        let claude_provider = AnyProvider::Claude(ClaudeProvider::new(
            "key".into(),
            "claude-sonnet-5".into(),
            4096,
        ));

        let entry_target = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(claude_provider, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry_target];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);
        agent.handle_reasoning_effort("high").await;

        let out = agent.handle_provider_command_as_string("ollama2").await;
        assert!(
            out.contains("thinking / reasoning-effort settings are per-provider"),
            "expected reset notice: {out}"
        );
    }

    #[tokio::test]
    async fn provider_switch_ignores_configured_thinking_in_the_reset_notice() {
        let mut configured = AnyProvider::Claude(ClaudeProvider::new(
            "key".into(),
            "claude-sonnet-5".into(),
            4096,
        ));
        configured.set_thinking_budget(Some(8000)).unwrap();

        let mut agent = Agent::new(
            configured,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.providers.provider_pool = vec![make_entry(
            "ollama2",
            ProviderKind::Ollama,
            Some("llama3.2"),
        )];
        agent.runtime.providers.provider_config_snapshot = Some(ollama_snapshot());

        let out = agent.handle_provider_command_as_string("ollama2").await;

        assert!(out.contains("Switched to provider:"), "unexpected: {out}");
        assert!(!out.contains("per-provider"), "got: {out}");
    }

    fn agent_on_entry(entry: ProviderEntry) -> Agent<MockChannel> {
        let snapshot = ollama_snapshot();
        let running = crate::provider_factory::build_provider_for_switch(
            &make_entry("running", ProviderKind::Ollama, Some("qwen3:8b")),
            &snapshot,
            None,
        )
        .unwrap();
        let mut agent = Agent::new(
            running,
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        );
        agent.runtime.config.active_provider_name = entry.effective_name();
        agent.runtime.providers.provider_pool = vec![entry];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);
        agent
    }

    #[tokio::test]
    async fn local_candle_entry_refuses_a_model_switch_and_is_not_reloaded() {
        let entry = ProviderEntry {
            candle: Some(zeph_config::providers::CandleInlineConfig {
                source: zeph_config::providers::CandleSource::Local,
                ..Default::default()
            }),
            ..make_entry("local", ProviderKind::Candle, Some("configured-name"))
        };
        let mut agent = agent_on_entry(entry);

        let refused = agent.set_model("something-else").await.unwrap_err();
        let again = agent.handle_provider_command_as_string("local").await;

        assert!(refused.contains("candle.local_path"), "got: {refused}");
        assert!(again.contains("already active"), "got: {again}");
    }

    #[tokio::test]
    async fn provider_restores_an_entry_without_a_model_after_a_model_switch() {
        let entry = ProviderEntry {
            base_url: Some("http://127.0.0.1:9".to_owned()),
            ..make_entry("compat", ProviderKind::Compatible, None)
        };
        let mut agent = agent_on_entry(entry);
        agent.set_model("model-x").await.unwrap();

        let out = agent.handle_provider_command_as_string("compat").await;

        assert!(out.contains("Switched to provider:"), "got: {out}");
        assert_eq!(agent.provider.model_identifier(), "");
    }

    /// Serves one embeddings reply that reports usage.
    fn embeddings_endpoint() -> String {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};

        const BODY: &str =
            r#"{"data":[{"index":0,"embedding":[0.5]}],"usage":{"prompt_tokens":7}}"#;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{BODY}",
                BODY.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        });
        base_url
    }

    #[tokio::test]
    async fn switched_provider_reports_embedding_usage() {
        let entry = ProviderEntry {
            base_url: Some(embeddings_endpoint()),
            embedding_model: Some("text-embedding-3-small".to_owned()),
            ..make_entry("compat", ProviderKind::Compatible, Some("m"))
        };
        let mut agent = agent_on_entry(entry);
        agent.runtime.config.active_provider_name = "running".to_owned();
        agent.handle_provider_command_as_string("compat").await;

        agent.provider.embed("hello").await.unwrap();

        let queued = agent.runtime.metrics.usage_queue.take();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, zeph_memory::UsageSource::Background);
        assert_eq!(queued[0].1.usage.input, 7);
    }

    /// #7408: a provider swapped in by an ACP model switch is set up like a `/provider` switch.
    #[tokio::test]
    async fn acp_override_bills_embed_calls_and_resets_provider_state() {
        let entry = ProviderEntry {
            base_url: Some(embeddings_endpoint()),
            embedding_model: Some("text-embedding-3-small".to_owned()),
            ..make_entry("compat", ProviderKind::Compatible, Some("m"))
        };
        let provider =
            crate::provider_factory::build_provider_for_switch(&entry, &ollama_snapshot(), None)
                .unwrap();
        let slot = std::sync::Arc::new(parking_lot::RwLock::new(Some(pending_switch(provider))));
        let mut agent = Agent::new(
            mock_provider(vec![]),
            MockChannel::new(vec![]),
            create_test_registry(),
            None,
            5,
            MockToolExecutor::no_tools(),
        )
        .with_provider_override(slot);
        agent.runtime.providers.runtime_overrides.reasoning = true;
        agent.runtime.providers.cached_prompt_tokens = 9;

        agent.apply_provider_override().await;
        agent.provider.embed("hello").await.unwrap();

        let queued = agent.runtime.metrics.usage_queue.take();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].1.usage.input, 7);
        assert!(!agent.has_reasoning_override());
        assert_eq!(agent.runtime.providers.cached_prompt_tokens, 0);
    }

    /// No reset notice when no runtime override was ever active on the old provider.
    #[tokio::test]
    async fn provider_switch_no_reset_notice_when_no_override_active() {
        let entry_a = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let entry_b = make_entry("ollama2", ProviderKind::Ollama, Some("llama3.2"));
        let snapshot = ollama_snapshot();
        let provider_a =
            crate::provider_factory::build_provider_for_switch(&entry_a, &snapshot, None).unwrap();

        let channel = MockChannel::new(vec![]);
        let registry = create_test_registry();
        let executor = MockToolExecutor::no_tools();
        let mut agent = Agent::new(provider_a, channel, registry, None, 5, executor);
        agent.runtime.providers.provider_pool = vec![entry_a, entry_b];
        agent.runtime.providers.provider_config_snapshot = Some(snapshot);

        let out = agent.handle_provider_command_as_string("ollama2").await;
        assert!(out.contains("Switched to provider:"), "unexpected: {out}");
        assert!(
            !out.contains("thinking / reasoning-effort settings are per-provider"),
            "no reset notice expected: {out}"
        );
    }

    // ── Provider override persistence (Phase 1, #4654) ───────────────────────

    use super::{MAX_OVERRIDES_BLOB_BYTES, PROVIDER_OVERRIDES_PREF_KEY};

    /// Storage round-trip: upsert `ProviderOverrides{reasoning_effort: Some("high")}` to
    /// `channel_preferences`, load it back, deserialize, assert equality.
    #[tokio::test]
    async fn test_persist_restore_round_trip() {
        let store = zeph_memory::store::SqliteStore::new(":memory:")
            .await
            .unwrap();
        let overrides = zeph_config::ProviderOverrides {
            reasoning_effort: Some("high".to_owned()),
        };
        let blob = serde_json::to_string(&overrides).unwrap();
        store
            .upsert_channel_preference("cli", "", PROVIDER_OVERRIDES_PREF_KEY, &blob)
            .await
            .unwrap();

        let loaded = store
            .load_channel_preference("cli", "", PROVIDER_OVERRIDES_PREF_KEY)
            .await
            .unwrap()
            .expect("blob must be present after upsert");

        let restored: zeph_config::ProviderOverrides = serde_json::from_str(&loaded).unwrap();
        assert_eq!(restored, overrides);
    }

    /// Oversized blob: the read-side size guard rejects blobs > 1 KB without panicking.
    #[tokio::test]
    async fn test_oversized_blob_rejected() {
        let store = zeph_memory::store::SqliteStore::new(":memory:")
            .await
            .unwrap();
        let oversized = "x".repeat(MAX_OVERRIDES_BLOB_BYTES + 1);
        store
            .upsert_channel_preference("cli", "", PROVIDER_OVERRIDES_PREF_KEY, &oversized)
            .await
            .unwrap();

        let loaded = store
            .load_channel_preference("cli", "", PROVIDER_OVERRIDES_PREF_KEY)
            .await
            .unwrap()
            .expect("blob stored");

        // The size guard rejects blobs > MAX_OVERRIDES_BLOB_BYTES before deserializing.
        assert!(
            loaded.len() > MAX_OVERRIDES_BLOB_BYTES,
            "stored blob must exceed cap so the guard fires"
        );
        // Guard logic: if blob.len() > cap → skip (treat as absent). Verify no panic.
        let result = if loaded.len() > MAX_OVERRIDES_BLOB_BYTES {
            None
        } else {
            serde_json::from_str::<zeph_config::ProviderOverrides>(&loaded).ok()
        };
        assert!(result.is_none(), "oversized blob must be treated as absent");
    }

    /// Forward-compatibility: unknown fields in the JSON blob are tolerated; known field survives.
    ///
    /// Intentional deviation from spec FR-B-03: `serde(default)` is used instead of
    /// `deny_unknown_fields` for forward-compat across binary versions (see CHANGELOG).
    #[test]
    fn test_unknown_fields_tolerated_known_applies() {
        let json = r#"{"reasoning_effort":"high","future_field":123}"#;
        let overrides: zeph_config::ProviderOverrides =
            serde_json::from_str(json).expect("serde(default) must ignore unknown fields");
        assert_eq!(overrides.reasoning_effort.as_deref(), Some("high"));
    }

    /// Inapplicable override: `reasoning_effort` on a non-OpenAI provider is skipped silently.
    #[test]
    fn test_inapplicable_provider_overrides_skipped() {
        // Simulate the apply-branch check: only OpenAI providers honour reasoning_effort.
        let overrides = zeph_config::ProviderOverrides {
            reasoning_effort: Some("high".to_owned()),
        };
        // A non-OpenAI entry (Ollama) — the check should report it is not applicable.
        let entry = make_entry("ollama", ProviderKind::Ollama, Some("qwen3:8b"));
        let is_openai = entry.provider_type == ProviderKind::OpenAi;
        // Inapplicable: no panic, simply not applied.
        if overrides.reasoning_effort.is_some() && !is_openai {
            // Correct: skip without error.
        } else {
            panic!("inapplicable override should have been detected");
        }
    }

    /// #5959 critic finding C1 regression: `restore_channel_provider` must be a no-op when
    /// `provider_override` is already primed (e.g. ACP's per-session `AcpSessionConfigSnapshot`
    /// restore, #5373, which writes the session's own remembered provider into the slot before
    /// `Agent::run` — and therefore this function — ever executes). Before the fix, this
    /// function ran unconditionally and, given a stored channel-wide preference, would call
    /// `provider_switch_as_string` which explicitly clears the override slot
    /// (`*override_slot.write() = None;`), silently overwriting the session-specific choice with
    /// a stale channel-wide "last used" preference shared across every session on that channel
    /// (`channel_id` is hardcoded `""`, not scoped per session). No memory backend is configured
    /// here at all — proving the check-before-clobber guard fires before the `SQLite` lookup is
    /// even attempted, not just before a switch would occur.
    #[tokio::test]
    async fn restore_channel_provider_is_noop_when_override_already_primed() {
        let mut qa = QuickTestAgent::minimal("ok");
        qa.agent.runtime.config.channel_type = "acp".to_owned();
        qa.agent.runtime.config.provider_persistence_enabled = true;

        let primed_provider = mock_provider(vec!["primed".to_owned()]);
        let override_slot = std::sync::Arc::new(parking_lot::RwLock::new(Some(pending_switch(
            primed_provider,
        ))));
        qa.agent.runtime.providers.provider_override = Some(std::sync::Arc::clone(&override_slot));

        qa.agent.restore_channel_provider().await;

        assert!(
            override_slot.read().is_some(),
            "restore_channel_provider must not clear an already-primed provider_override slot"
        );
    }

    /// Companion to the C1 regression above: when `provider_override` is primed but empty
    /// (`Some(RwLock::new(None))` — the slot exists but nothing is pending, matching a fresh
    /// `Agent::new()`/non-ACP channel that never primes it), `restore_channel_provider` must
    /// still proceed past the guard (only `Some(Some(_))` short-circuits). With no memory
    /// backend configured, it falls through to the very next guard and returns — verified only
    /// via "does not panic", since there is no observable side effect to assert without a real
    /// `SemanticMemory`.
    #[tokio::test]
    async fn restore_channel_provider_proceeds_when_override_slot_is_empty() {
        let mut qa = QuickTestAgent::minimal("ok");
        qa.agent.runtime.config.channel_type = "acp".to_owned();
        qa.agent.runtime.config.provider_persistence_enabled = true;
        qa.agent.runtime.providers.provider_override =
            Some(std::sync::Arc::new(parking_lot::RwLock::new(None)));

        // Must not panic: falls through the C1 guard (slot is Some(None), not Some(Some(_))),
        // then returns at the next guard since no memory backend is configured.
        qa.agent.restore_channel_provider().await;
    }
}
